//! Postgres storage. Every write happens inside an organization-scoped
//! transaction and appends an event in that same transaction, so a change
//! and its event either both land or neither does.

pub use payvy_domain::permissions::Role;
mod ai_usage;
pub use ai_usage::*;
mod entitlements;
pub use entitlements::*;
mod invoice_reviews;
pub use invoice_reviews::*;
mod ledger;
pub use ledger::*;
pub mod credits;
pub mod custom_fields;
mod disputes;
pub mod ledger_oauth;
pub mod payables;
pub use disputes::*;
pub mod nacha;
mod notifications;
mod oauth;
mod remittances;
mod request_notifications;
pub use remittances::*;
pub use request_notifications::*;
mod operator;
#[macro_use]
mod columns {
    macro_rules! bill_cols {
        () => {
            "b.id, b.vendor_id, v.name AS vendor_name, b.workflow_id, b.rule_set_version_id, b.invoice_number, b.invoice_key, b.invoice_date,
    b.due_date, b.amount_cents, b.currency, b.memo, b.external_ref, b.state, b.received_at, b.released_at, b.released_by, b.released_vendor_card_id,
    b.release_by_person, b.paid_on, b.paid_method, b.paid_reference, b.closed_reason, b.created_by, b.arrangement_id, b.policy_version_id,
    b.po_reference, b.service_address, b.custom"
        };
    }
}
pub mod bill_messages;
pub mod portal;
pub mod portal_payment_details;
pub mod portal_uploads;
mod reader_keys;
pub mod requests;
mod roles;
pub mod sso;
pub mod suite;
pub mod vendor_api_keys;
pub mod vendor_documents;
pub mod vendor_groups;
pub mod webhooks;
pub mod workflow_rules;
pub use notifications::*;
pub use oauth::*;
pub use operator::*;
pub use reader_keys::*;
pub use roles::*;

use chrono::{DateTime, NaiveDate, Utc};
use payvy_domain::Cents;
use payvy_domain::bills::{Line, State};
use payvy_domain::pages::PageRef;
use payvy_domain::workflow::{Approval, Signal, Workflow};
use serde::{Deserialize, Serialize};
use sqlx::postgres::{PgPool, PgPoolOptions, PgRow};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

pub type Tx = Transaction<'static, Postgres>;

pub const DEFAULT_ORG: Uuid = Uuid::from_u128(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    Person,
    Agent,
    /// A vendor's contact, signed in to the vendor portal. Runs only
    /// `portal.*` commands, and only for its own vendor.
    VendorContact,
    /// A vendor's read-only API key. Runs only read-only `portal.*`
    /// commands, and only for its own vendor.
    VendorKey,
}

impl ActorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ActorKind::Person => "person",
            ActorKind::Agent => "agent",
            ActorKind::VendorContact => "vendor_contact",
            ActorKind::VendorKey => "vendor_key",
        }
    }
}

#[derive(Clone)]
pub struct Store {
    pool: PgPool,
}

impl Store {
    pub async fn connect(database_url: &str) -> anyhow::Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .connect(database_url)
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Self { pool })
    }

    /// A transaction scoped to one organization by row-level security.
    pub async fn begin(&self, org_id: Uuid) -> anyhow::Result<Tx> {
        Self::scope(self.pool.begin().await?, org_id).await
    }

    /// Keep an entire list response (totals, workflow facts and rows) on one
    /// snapshot, including the role check that authorizes it.
    pub async fn begin_list(&self, org_id: Uuid) -> anyhow::Result<Tx> {
        Self::scope(
            self.pool
                .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
                .await?,
            org_id,
        )
        .await
    }

    async fn scope(mut tx: Tx, org_id: Uuid) -> anyhow::Result<Tx> {
        sqlx::query("SELECT set_config('payvy.org_id', $1, true)")
            .bind(org_id.to_string())
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }

    pub async fn ping(&self) -> anyhow::Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    /// The organization, key id, name and kind for an API key. None if unknown,
    /// revoked, or (for person keys) the person currently has a live directory
    /// suspension.
    pub async fn actor_for_key_hash(
        &self,
        key_hash: &str,
    ) -> anyhow::Result<Option<(Uuid, Uuid, String, ActorKind)>> {
        let row = sqlx::query(
            "SELECT id, org_id, actor, kind FROM api_keys WHERE key_hash = $1 AND revoked_at IS NULL",
        )
        .bind(key_hash)
        .fetch_optional(&self.pool)
        .await?;
        let Some(r) = row else {
            return Ok(None);
        };
        let org_id: Uuid = r.get("org_id");
        let key_id: Uuid = r.get("id");
        let actor: String = r.get("actor");
        let kind = if r.get::<String, _>("kind") == "person" {
            ActorKind::Person
        } else {
            ActorKind::Agent
        };
        if kind == ActorKind::Person && self.actor_has_live_suspension(org_id, &actor).await? {
            return Ok(None);
        }
        Ok(Some((org_id, key_id, actor, kind)))
    }

    async fn actor_has_live_suspension(&self, org_id: Uuid, actor: &str) -> anyhow::Result<bool> {
        let mut tx = self.begin(org_id).await?;
        let suspended: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                   FROM directory_suspensions ds
                   JOIN people p ON p.id = ds.person_id AND p.org_id = ds.org_id
                  WHERE ds.org_id = $1 AND p.actor = $2 AND p.removed_at IS NULL
             )",
        )
        .bind(org_id)
        .bind(actor)
        .fetch_one(&mut *tx)
        .await?;
        tx.rollback().await?;
        Ok(suspended)
    }

    async fn person_has_live_suspension(
        &self,
        org_id: Uuid,
        person_id: Uuid,
    ) -> anyhow::Result<bool> {
        let mut tx = self.begin(org_id).await?;
        let suspended = suite::is_person_suspended(&mut tx, org_id, person_id).await?;
        tx.rollback().await?;
        Ok(suspended)
    }

    pub async fn insert_api_key(
        &self,
        org_id: Uuid,
        actor: &str,
        kind: ActorKind,
        key_hash: &str,
    ) -> anyhow::Result<Uuid> {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO api_keys (id, org_id, actor, kind, key_hash) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(id)
        .bind(org_id)
        .bind(actor)
        .bind(kind.as_str())
        .bind(key_hash)
        .execute(&self.pool)
        .await?;
        Ok(id)
    }
}

/// True when this organization has this unrevoked agent key.
/// `api_keys` has no row-level security, so the organization is an explicit predicate.
pub async fn live_agent_key(tx: &mut Tx, org: Uuid, key_id: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT 1 AS ok FROM api_keys \
         WHERE id = $1 AND org_id = $2 AND kind = 'agent' AND revoked_at IS NULL",
    )
    .bind(key_id)
    .bind(org)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

/// An agent's API key as Settings lists it: never the key or its hash.
#[derive(Debug, Clone, Serialize)]
pub struct AgentKey {
    pub id: Uuid,
    pub actor: String,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

fn agent_key_from(r: &sqlx::postgres::PgRow) -> AgentKey {
    use sqlx::Row;
    AgentKey {
        id: r.get("id"),
        actor: r.get("actor"),
        created_at: r.get("created_at"),
        revoked_at: r.get("revoked_at"),
    }
}

/// This organization's agent keys, live first, newest first.
/// `api_keys` has no row-level security, so the organization is an explicit predicate.
pub async fn agent_keys(tx: &mut Tx, org: Uuid) -> anyhow::Result<Vec<AgentKey>> {
    let rows = sqlx::query(
        "SELECT id, actor, created_at, revoked_at FROM api_keys \
         WHERE org_id = $1 AND kind = 'agent' \
         ORDER BY revoked_at IS NOT NULL, created_at DESC",
    )
    .bind(org)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(agent_key_from).collect())
}

/// Stores an agent key's hash inside the command's transaction, so the key
/// and its event commit together.
pub async fn insert_agent_key(
    tx: &mut Tx,
    org: Uuid,
    id: Uuid,
    actor: &str,
    key_hash: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO api_keys (id, org_id, actor, kind, key_hash, created_at) \
         VALUES ($1, $2, $3, 'agent', $4, $5)",
    )
    .bind(id)
    .bind(org)
    .bind(actor)
    .bind(key_hash)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Revokes one of this organization's agent keys. None when there is no such
/// agent key; Some with `revoked_at` already set when it was revoked before.
pub async fn revoke_agent_key(
    tx: &mut Tx,
    org: Uuid,
    id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<(AgentKey, bool)>> {
    let row = sqlx::query(
        "SELECT id, actor, created_at, revoked_at FROM api_keys \
         WHERE id = $1 AND org_id = $2 AND kind = 'agent' FOR UPDATE",
    )
    .bind(id)
    .bind(org)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let mut key = agent_key_from(&row);
    if key.revoked_at.is_some() {
        return Ok(Some((key, false)));
    }
    sqlx::query("UPDATE api_keys SET revoked_at = $3 WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    key.revoked_at = Some(at);
    Ok(Some((key, true)))
}

// ── Events and confirm tokens ───────────────────────────────────────────────

pub async fn append_event(
    tx: &mut Tx,
    org_id: Uuid,
    kind: &str,
    entity_id: Option<Uuid>,
    actor: &str,
    payload: &serde_json::Value,
    now: DateTime<Utc>,
) -> anyhow::Result<i64> {
    let row = sqlx::query(
        "INSERT INTO events (org_id, kind, entity_id, actor, payload, created_at) VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
    )
    .bind(org_id)
    .bind(kind)
    .bind(entity_id)
    .bind(actor)
    .bind(payload)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("id"))
}

#[derive(Debug, Serialize)]
pub struct Event {
    pub id: i64,
    pub kind: String,
    pub entity_id: Option<Uuid>,
    pub actor: String,
    pub payload: serde_json::Value,
    pub at: DateTime<Utc>,
}

fn event(r: &sqlx::postgres::PgRow) -> Event {
    Event {
        id: r.get("id"),
        kind: r.get("kind"),
        entity_id: r.get("entity_id"),
        actor: r.get("actor"),
        payload: r.get("payload"),
        at: r.get("created_at"),
    }
}

/// Newest first. `entity` also matches events whose payload names it as
/// `bill_id`, `vendor_id` or `proposal_id`.
pub async fn list_events(
    tx: &mut Tx,
    entity: Option<Uuid>,
    limit: i64,
) -> anyhow::Result<Vec<Event>> {
    list_events_filtered(tx, entity, &[], limit).await
}

/// Newest first, keeping only `kinds` when non-empty.
pub async fn list_events_filtered(
    tx: &mut Tx,
    entity: Option<Uuid>,
    kinds: &[String],
    limit: i64,
) -> anyhow::Result<Vec<Event>> {
    let rows = sqlx::query(
        "SELECT id, kind, entity_id, actor, payload, created_at FROM events
         WHERE ($1::uuid IS NULL OR entity_id = $1
            OR payload->>'bill_id' = $1::text OR payload->>'vendor_id' = $1::text
            OR payload->>'proposal_id' = $1::text)
           AND (cardinality($2::text[]) = 0 OR kind = ANY($2::text[]))
         ORDER BY id DESC LIMIT $3",
    )
    .bind(entity)
    .bind(kinds)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(event).collect())
}

/// Forward from a cursor: events with `id > after_id`, oldest first, and
/// none created after `not_after` (the reader's safety margin, so a
/// transaction that started earlier and commits later is not skipped).
/// Id order and stamp order can differ, so the read also stops at the
/// first event still inside the margin: it returns nothing at or past
/// the lowest young id above `after_id`. That boundary is computed over
/// all of the company's events, before the kinds and entity filters, so
/// a young event the reader did not ask for still holds the cursor back.
pub async fn list_events_after(
    tx: &mut Tx,
    entity: Option<Uuid>,
    kinds: &[String],
    after_id: i64,
    not_after: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<Event>> {
    let rows = sqlx::query(
        "SELECT id, kind, entity_id, actor, payload, created_at FROM events
         WHERE id > $1 AND created_at <= $2
           AND id < COALESCE(
             (SELECT min(young.id) FROM events young
              WHERE young.id > $1 AND young.created_at > $2),
             9223372036854775807)
           AND ($3::uuid IS NULL OR entity_id = $3
            OR payload->>'bill_id' = $3::text OR payload->>'vendor_id' = $3::text
            OR payload->>'proposal_id' = $3::text)
           AND (cardinality($4::text[]) = 0 OR kind = ANY($4::text[]))
         ORDER BY id ASC LIMIT $5",
    )
    .bind(after_id)
    .bind(not_after)
    .bind(entity)
    .bind(kinds)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(event).collect())
}

/// Marks a confirm token used. False if it was already used, so a retried
/// commit can never apply twice. Runs in the command's own transaction.
pub async fn consume_confirm_token(
    tx: &mut Tx,
    org_id: Uuid,
    token: &str,
    command: &str,
) -> anyhow::Result<bool> {
    let inserted = sqlx::query(
        "INSERT INTO used_confirm_tokens (token, org_id, command) VALUES ($1, $2, $3) ON CONFLICT (token) DO NOTHING",
    )
    .bind(token)
    .bind(org_id)
    .bind(command)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

// ── Vendors ─────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct Vendor {
    pub id: Uuid,
    pub name: String,
    pub email: Option<String>,
    pub terms_days: Option<i32>,
    /// Where remittance emails go; set only by a person, never the
    /// ordinary contact email above (agents and extraction can write it).
    pub remittance_email: Option<String>,
    /// `follow` the company setting (default), `always`, or `never`.
    pub remittance_mode: String,
    /// Who owns the relationship (request workflows). A Vendor owner sees
    /// only the vendors they own.
    pub owner_actor: Option<String>,
    /// Company-defined custom field values (JSON object keyed by field key).
    pub custom: serde_json::Value,
}

fn vendor(r: &PgRow) -> Vendor {
    Vendor {
        id: r.get("id"),
        name: r.get("name"),
        email: r.get("email"),
        terms_days: r.get("terms_days"),
        remittance_email: r.get("remittance_email"),
        remittance_mode: r.get("remittance_mode"),
        owner_actor: r.get("owner_actor"),
        custom: r.get("custom"),
    }
}

/// Sets or clears who owns a vendor. None when there is no such vendor.
pub async fn set_vendor_owner(
    tx: &mut Tx,
    id: Uuid,
    owner: Option<&str>,
) -> anyhow::Result<Option<Vendor>> {
    let row = sqlx::query(
        "UPDATE vendors SET owner_actor = $2 WHERE id = $1
         RETURNING id, name, email, terms_days, remittance_email, remittance_mode, owner_actor, custom",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor))
}

/// The vendors one person owns, by name.
pub async fn vendors_owned_by(tx: &mut Tx, owner: &str) -> anyhow::Result<Vec<Vendor>> {
    let rows = sqlx::query(
        "SELECT id, name, email, terms_days, remittance_email, remittance_mode, owner_actor, custom
         FROM vendors WHERE owner_actor = $1 ORDER BY lower(name)",
    )
    .bind(owner)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(vendor).collect())
}

/// The vendors one person owns, optionally filtered by `q` and up to 3 custom
/// field filter slots.
pub async fn vendors_owned_by_filtered(
    tx: &mut Tx,
    owner: &str,
    q: Option<&str>,
    text_keys: &[String],
    slots: &payvy_domain::custom_fields::CustomFilterSlots,
) -> anyhow::Result<Vec<Vendor>> {
    let rows = sqlx::query(
        "SELECT id, name, email, terms_days, remittance_email, remittance_mode, owner_actor, custom
         FROM vendors v
         WHERE v.owner_actor = $1
           AND ($2::text IS NULL OR strpos(lower(v.name), lower($2)) > 0
                OR strpos(lower(coalesce(v.email, '')), lower($2)) > 0
                OR EXISTS (
                    SELECT 1 FROM unnest($3::text[]) AS tk
                    WHERE jsonb_typeof(v.custom->tk) = 'string'
                      AND strpos(lower(v.custom->>tk), lower($2)) > 0
                ))
           AND ($4::text IS NULL OR (v.custom ? $4 AND (v.custom->>$4) = ANY($5::text[])))
           AND ($6::text IS NULL OR (v.custom ? $6 AND (v.custom->>$6) = ANY($7::text[])))
           AND ($8::text IS NULL OR (v.custom ? $8 AND (v.custom->>$8) = ANY($9::text[])))
         ORDER BY lower(v.name)",
    )
    .bind(owner)
    .bind(q)
    .bind(text_keys)
    .bind(slots.key(0))
    .bind(slots.vals(0))
    .bind(slots.key(1))
    .bind(slots.vals(1))
    .bind(slots.key(2))
    .bind(slots.vals(2))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(vendor).collect())
}

pub async fn insert_vendor(
    tx: &mut Tx,
    org_id: Uuid,
    name: &str,
    email: Option<&str>,
    terms_days: Option<i32>,
) -> anyhow::Result<Vendor> {
    let row = sqlx::query(
        "INSERT INTO vendors (id, org_id, name, email, terms_days) VALUES ($1, $2, $3, $4, $5)
         RETURNING id, name, email, terms_days, remittance_email, remittance_mode, owner_actor, custom",
    )
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(name)
    .bind(email)
    .bind(terms_days)
    .fetch_one(&mut **tx)
    .await?;
    Ok(vendor(&row))
}

pub async fn get_vendor(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Vendor>> {
    let row = sqlx::query("SELECT id, name, email, terms_days, remittance_email, remittance_mode, owner_actor, custom FROM vendors WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(vendor))
}

pub async fn lock_vendor(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Vendor>> {
    let row = sqlx::query("SELECT id, name, email, terms_days, remittance_email, remittance_mode, owner_actor, custom FROM vendors WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(vendor))
}

/// Replaces a vendor's name, email and payment terms. None when there is no
/// such vendor.
pub async fn update_vendor(
    tx: &mut Tx,
    id: Uuid,
    name: &str,
    email: Option<&str>,
    terms_days: Option<i32>,
) -> anyhow::Result<Option<Vendor>> {
    let row = sqlx::query(
        "UPDATE vendors SET name = $2, email = $3, terms_days = $4 WHERE id = $1
         RETURNING id, name, email, terms_days, remittance_email, remittance_mode, owner_actor, custom",
    )
    .bind(id)
    .bind(name)
    .bind(email)
    .bind(terms_days)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor))
}

pub async fn set_vendor_remittance_email(
    tx: &mut Tx,
    id: Uuid,
    email: Option<&str>,
) -> anyhow::Result<Option<Vendor>> {
    let row = sqlx::query(
        "UPDATE vendors SET remittance_email = $2 WHERE id = $1
         RETURNING id, name, email, terms_days, remittance_email, remittance_mode, owner_actor, custom",
    )
    .bind(id)
    .bind(email)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor))
}

pub async fn set_vendor_remittance_mode(
    tx: &mut Tx,
    id: Uuid,
    mode: &str,
) -> anyhow::Result<Option<Vendor>> {
    let row = sqlx::query(
        "UPDATE vendors SET remittance_mode = $2 WHERE id = $1
         RETURNING id, name, email, terms_days, remittance_email, remittance_mode, owner_actor, custom",
    )
    .bind(id)
    .bind(mode)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OpenTotal {
    pub currency: String,
    pub count: i64,
    pub total_cents: Cents,
}

#[derive(Debug, Serialize)]
pub struct VendorSummary {
    #[serde(flatten)]
    pub vendor: Vendor,
    pub open_bills: i64,
    pub open_cents: Cents,
    /// Open totals grouped by currency; `open_cents` is the USD total only
    /// (kept for existing readers) and is never a cross-currency sum.
    pub open_by_currency: Vec<OpenTotal>,
    /// True when the vendor has its own active workflow rather than the
    /// organization default.
    pub own_workflow: bool,
    /// Workflow proposals for this vendor waiting for a person.
    pub workflow_proposals: i64,
}

pub async fn list_vendors(tx: &mut Tx) -> anyhow::Result<Vec<VendorSummary>> {
    list_vendors_filtered(
        tx,
        None,
        &[],
        &payvy_domain::custom_fields::CustomFilterSlots::default(),
    )
    .await
}

pub async fn list_vendors_filtered(
    tx: &mut Tx,
    q: Option<&str>,
    text_keys: &[String],
    slots: &payvy_domain::custom_fields::CustomFilterSlots,
) -> anyhow::Result<Vec<VendorSummary>> {
    let rows = sqlx::query(
        "SELECT v.id, v.name, v.email, v.terms_days, v.remittance_email, v.remittance_mode, v.owner_actor, v.custom,
                count(b.id) AS open_bills, coalesce(sum(b.amount_cents) FILTER (WHERE b.currency = 'USD'), 0)::bigint AS open_cents,
                coalesce((SELECT jsonb_agg(x) FROM (SELECT b2.currency AS currency, count(*) AS count, sum(b2.amount_cents)::bigint AS total_cents FROM bills b2 WHERE b2.vendor_id = v.id AND b2.state = 'open' GROUP BY b2.currency ORDER BY b2.currency) x), '[]'::jsonb) AS open_by_currency,
                EXISTS (SELECT 1 FROM workflows w WHERE w.vendor_id = v.id AND w.status = 'active')
                    AS own_workflow,
                (SELECT count(*) FROM workflows w WHERE w.vendor_id = v.id AND w.status = 'proposed')
                    AS workflow_proposals
         FROM vendors v LEFT JOIN bills b ON b.vendor_id = v.id AND b.state = 'open'
         -- open_cents below is USD-only; see open_by_currency for the rest
         WHERE ($1::text IS NULL OR strpos(lower(v.name), lower($1)) > 0
                OR strpos(lower(coalesce(v.email, '')), lower($1)) > 0
                OR EXISTS (
                    SELECT 1 FROM unnest($2::text[]) AS tk
                    WHERE jsonb_typeof(v.custom->tk) = 'string'
                      AND strpos(lower(v.custom->>tk), lower($1)) > 0
                ))
           AND ($3::text IS NULL OR (v.custom ? $3 AND (v.custom->>$3) = ANY($4::text[])))
           AND ($5::text IS NULL OR (v.custom ? $5 AND (v.custom->>$5) = ANY($6::text[])))
           AND ($7::text IS NULL OR (v.custom ? $7 AND (v.custom->>$7) = ANY($8::text[])))
         GROUP BY v.id ORDER BY lower(v.name)",
    )
    .bind(q)
    .bind(text_keys)
    .bind(slots.key(0))
    .bind(slots.vals(0))
    .bind(slots.key(1))
    .bind(slots.vals(1))
    .bind(slots.key(2))
    .bind(slots.vals(2))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| VendorSummary {
            vendor: vendor(r),
            open_bills: r.get("open_bills"),
            open_cents: r.get("open_cents"),
            open_by_currency: serde_json::from_value(
                r.get::<serde_json::Value, _>("open_by_currency"),
            )
            .unwrap_or_default(),
            own_workflow: r.get("own_workflow"),
            workflow_proposals: r.get("workflow_proposals"),
        })
        .collect())
}

#[derive(Debug, Serialize)]
pub struct VendorAccount {
    pub id: Uuid,
    pub account_number: String,
    pub location: Option<String>,
}

/// Serialize ownership checks and inserts for equivalent printed numbers in one company.
pub async fn lock_vendor_account(tx: &mut Tx, org: Uuid, number: &str) -> anyhow::Result<()> {
    let key = payvy_domain::bills::invoice_key(number);
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("payvy.vendor_account.{org}.{key}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// None when the vendor already has this account number.
pub async fn insert_vendor_account(
    tx: &mut Tx,
    org_id: Uuid,
    vendor_id: Uuid,
    account_number: &str,
    location: Option<&str>,
) -> anyhow::Result<Option<VendorAccount>> {
    lock_vendor_account(tx, org_id, account_number).await?;
    let row = sqlx::query(
        "INSERT INTO vendor_accounts (id, org_id, vendor_id, account_number, location) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (org_id, vendor_id, account_number) DO NOTHING
         RETURNING id, account_number, location",
    )
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(vendor_id)
    .bind(account_number)
    .bind(location)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| VendorAccount {
        id: r.get("id"),
        account_number: r.get("account_number"),
        location: r.get("location"),
    }))
}

/// Removes one of a vendor's account numbers. None when the vendor has no
/// such account.
pub async fn delete_vendor_account(
    tx: &mut Tx,
    vendor_id: Uuid,
    account_id: Uuid,
) -> anyhow::Result<Option<VendorAccount>> {
    let row = sqlx::query(
        "DELETE FROM vendor_accounts WHERE id = $1 AND vendor_id = $2
         RETURNING id, account_number, location",
    )
    .bind(account_id)
    .bind(vendor_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| VendorAccount {
        id: r.get("id"),
        account_number: r.get("account_number"),
        location: r.get("location"),
    }))
}

pub async fn vendor_accounts(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<Vec<VendorAccount>> {
    let rows = sqlx::query(
        "SELECT id, account_number, location FROM vendor_accounts WHERE vendor_id = $1 ORDER BY account_number",
    )
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| VendorAccount {
            id: r.get("id"),
            account_number: r.get("account_number"),
            location: r.get("location"),
        })
        .collect())
}

// ── Workflows ───────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct WorkflowRow {
    pub id: Uuid,
    pub vendor_id: Option<Uuid>,
    pub workflow: Workflow,
    pub status: String,
    pub reason: Option<String>,
    pub proposed_by: String,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

macro_rules! workflow_cols {
    () => {
        "id, vendor_id, definition, status, reason, proposed_by, decided_by, decided_at, created_at"
    };
}

fn workflow_row(r: &PgRow) -> anyhow::Result<WorkflowRow> {
    Ok(WorkflowRow {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        workflow: serde_json::from_value(r.get("definition"))?,
        status: r.get("status"),
        reason: r.get("reason"),
        proposed_by: r.get("proposed_by"),
        decided_by: r.get("decided_by"),
        decided_at: r.get("decided_at"),
        created_at: r.get("created_at"),
    })
}

/// The active workflow for a vendor, or with None the organization default.
/// Doesn't fall back from vendor to default: see `effective_workflow`.
pub async fn active_workflow(
    tx: &mut Tx,
    vendor_id: Option<Uuid>,
) -> anyhow::Result<Option<WorkflowRow>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        workflow_cols!(),
        " FROM workflows WHERE status = 'active' AND vendor_id IS NOT DISTINCT FROM $1"
    ))
    .bind(vendor_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(workflow_row).transpose()
}

/// What a vendor's new bills follow: its own workflow, else the
/// organization default, else None for the built-in default.
pub async fn effective_workflow(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Option<WorkflowRow>> {
    match active_workflow(tx, Some(vendor_id)).await? {
        Some(w) => Ok(Some(w)),
        None => active_workflow(tx, None).await,
    }
}

pub async fn get_workflow(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<WorkflowRow>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        workflow_cols!(),
        " FROM workflows WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(workflow_row).transpose()
}

pub async fn proposals(tx: &mut Tx, vendor_id: Option<Uuid>) -> anyhow::Result<Vec<WorkflowRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        workflow_cols!(),
        " FROM workflows WHERE status = 'proposed' AND vendor_id IS NOT DISTINCT FROM $1
         ORDER BY created_at"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(workflow_row).collect()
}

pub async fn insert_proposal(
    tx: &mut Tx,
    org_id: Uuid,
    vendor_id: Option<Uuid>,
    workflow: &Workflow,
    reason: Option<&str>,
    proposed_by: &str,
) -> anyhow::Result<WorkflowRow> {
    let row = sqlx::query(concat!(
        "INSERT INTO workflows (id, org_id, vendor_id, definition, status, reason, proposed_by)
         VALUES ($1, $2, $3, $4, 'proposed', $5, $6) RETURNING ",
        workflow_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(vendor_id)
    .bind(serde_json::to_value(workflow)?)
    .bind(reason)
    .bind(proposed_by)
    .fetch_one(&mut **tx)
    .await?;
    workflow_row(&row)
}

/// Moves a proposal to `active` (superseding the one it replaces) or to
/// `declined`. The caller has checked it is still `proposed`.
pub async fn decide_proposal(
    tx: &mut Tx,
    proposal: &WorkflowRow,
    accept: bool,
    actor: &str,
) -> anyhow::Result<()> {
    if accept {
        sqlx::query(
            "UPDATE workflows SET status = 'superseded' WHERE status = 'active' AND vendor_id IS NOT DISTINCT FROM $1",
        )
        .bind(proposal.vendor_id)
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query(
        "UPDATE workflows SET status = $2, decided_by = $3, decided_at = now() WHERE id = $1",
    )
    .bind(proposal.id)
    .bind(if accept { "active" } else { "declined" })
    .bind(actor)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// ── Bills ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct Bill {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub vendor_name: String,
    pub workflow_id: Option<Uuid>,
    /// The company rule set version pinned when this bill was created; None
    /// means no rules apply.
    pub rule_set_version_id: Option<Uuid>,
    pub invoice_number: String,
    #[serde(skip)]
    pub invoice_key: String,
    pub invoice_date: NaiveDate,
    pub due_date: Option<NaiveDate>,
    pub amount_cents: Cents,
    /// ISO 4217 currency of `amount_cents` (minor units for that currency).
    pub currency: String,
    pub memo: Option<String>,
    pub external_ref: Option<String>,
    pub state: State,
    pub received_at: DateTime<Utc>,
    pub released_at: Option<DateTime<Utc>>,
    pub released_by: Option<String>,
    #[serde(skip)]
    pub released_vendor_card_id: Option<Uuid>,
    /// A payment didn't go or came back: an automatic pay step now waits
    /// for a person to release the bill.
    pub release_by_person: bool,
    pub paid_on: Option<NaiveDate>,
    pub paid_method: Option<String>,
    pub paid_reference: Option<String>,
    pub closed_reason: Option<String>,
    pub created_by: String,
    /// The page arrangement of its document it uses; None for the original.
    pub arrangement_id: Option<Uuid>,
    /// The vendor PO policy version in force when this bill was created;
    /// None reads the registry defaults (every bill before 0025).
    pub policy_version_id: Option<Uuid>,
    /// The PO number the invoice printed, as read or entered.
    pub po_reference: Option<String>,
    /// Where the work was done, as the invoice printed it.
    pub service_address: Option<String>,
    /// Company-defined custom field values (JSON object keyed by field key).
    pub custom: serde_json::Value,
}

pub(crate) fn bill_from_row(r: &PgRow) -> anyhow::Result<Bill> {
    bill(r)
}

fn bill(r: &PgRow) -> anyhow::Result<Bill> {
    let state: String = r.get("state");
    Ok(Bill {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        vendor_name: r.get("vendor_name"),
        workflow_id: r.get("workflow_id"),
        rule_set_version_id: r.get("rule_set_version_id"),
        invoice_number: r.get("invoice_number"),
        invoice_key: r.get("invoice_key"),
        invoice_date: r.get("invoice_date"),
        due_date: r.get("due_date"),
        amount_cents: r.get("amount_cents"),
        currency: r.get("currency"),
        memo: r.get("memo"),
        external_ref: r.get("external_ref"),
        state: State::parse(&state).ok_or_else(|| anyhow::anyhow!("unknown bill state {state}"))?,
        received_at: r.get("received_at"),
        released_at: r.get("released_at"),
        released_by: r.get("released_by"),
        released_vendor_card_id: r.get("released_vendor_card_id"),
        release_by_person: r.get("release_by_person"),
        paid_on: r.get("paid_on"),
        paid_method: r.get("paid_method"),
        paid_reference: r.get("paid_reference"),
        closed_reason: r.get("closed_reason"),
        created_by: r.get("created_by"),
        arrangement_id: r.get("arrangement_id"),
        policy_version_id: r.get("policy_version_id"),
        po_reference: r.get("po_reference"),
        service_address: r.get("service_address"),
        custom: r.get("custom"),
    })
}

pub struct NewBill<'a> {
    pub vendor_id: Uuid,
    pub workflow_id: Option<Uuid>,
    pub rule_set_version_id: Option<Uuid>,
    pub invoice_number: &'a str,
    pub invoice_key: &'a str,
    pub invoice_date: NaiveDate,
    pub due_date: Option<NaiveDate>,
    pub amount_cents: Cents,
    pub currency: &'a str,
    pub memo: Option<&'a str>,
    pub external_ref: Option<&'a str>,
    pub lines: &'a [Line],
    pub created_by: &'a str,
    pub received_at: DateTime<Utc>,
    pub arrangement_id: Option<Uuid>,
    pub policy_version_id: Option<Uuid>,
    pub po_reference: Option<&'a str>,
    pub service_address: Option<&'a str>,
}

#[derive(Debug)]
pub enum InsertBill {
    Inserted(Uuid),
    /// A live bill from this vendor already has this invoice number.
    Duplicate(Uuid),
    /// A live bill already has this external_ref.
    ExternalRefTaken(Uuid),
}

pub async fn insert_bill(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewBill<'_>,
    allow_duplicate: bool,
) -> anyhow::Result<InsertBill> {
    if let Some(r) = new.external_ref {
        let found = sqlx::query("SELECT id FROM bills WHERE external_ref = $1 AND state <> 'void'")
            .bind(r)
            .fetch_optional(&mut **tx)
            .await?;
        if let Some(row) = found {
            return Ok(InsertBill::ExternalRefTaken(row.get("id")));
        }
    }
    let dup = sqlx::query(
        "SELECT id FROM bills WHERE vendor_id = $1 AND invoice_key = $2 AND state <> 'void'",
    )
    .bind(new.vendor_id)
    .bind(new.invoice_key)
    .fetch_optional(&mut **tx)
    .await?;
    // The unique index still holds when duplicates are allowed: the key
    // gets a suffix so the original stays the one that matches.
    let key = match (dup, allow_duplicate) {
        (Some(row), false) => return Ok(InsertBill::Duplicate(row.get("id"))),
        (Some(_), true) => format!("{}~{}", new.invoice_key, Uuid::new_v4().simple()),
        (None, _) => new.invoice_key.to_owned(),
    };
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO bills (id, org_id, vendor_id, workflow_id, rule_set_version_id, invoice_number, invoice_key, invoice_date, due_date,
                            amount_cents, currency, memo, external_ref, created_by, received_at, arrangement_id, policy_version_id,
                            po_reference, service_address)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)",
    )
    .bind(id)
    .bind(org_id)
    .bind(new.vendor_id)
    .bind(new.workflow_id)
    .bind(new.rule_set_version_id)
    .bind(new.invoice_number)
    .bind(key)
    .bind(new.invoice_date)
    .bind(new.due_date)
    .bind(new.amount_cents)
    .bind(new.currency)
    .bind(new.memo)
    .bind(new.external_ref)
    .bind(new.created_by)
    .bind(new.received_at)
    .bind(new.arrangement_id)
    .bind(new.policy_version_id)
    .bind(new.po_reference)
    .bind(new.service_address)
    .execute(&mut **tx)
    .await?;
    for (i, line) in new.lines.iter().enumerate() {
        sqlx::query(
            "INSERT INTO bill_lines (id, org_id, bill_id, position, description, amount_cents, account, quantity_micro, unit, unit_price_cents)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(Uuid::new_v4())
        .bind(org_id)
        .bind(id)
        .bind(i as i32)
        .bind(&line.description)
        .bind(line.amount_cents)
        .bind(&line.account)
        .bind(line.quantity.as_deref().and_then(payvy_domain::invoice_evidence::quantity_micro))
        .bind(&line.unit)
        .bind(line.unit_price_cents)
        .execute(&mut **tx)
        .await?;
    }
    Ok(InsertBill::Inserted(id))
}

/// Locks the bill for the rest of the transaction, so two people acting on
/// it at once are serialized.
/// A bill read without locking its row: for work that must not hold
/// locks across a network call (the ledger worker's posts).
pub async fn get_bill_read(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Bill>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        bill_cols!(),
        " FROM bills b JOIN vendors v ON v.id = b.vendor_id WHERE b.id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(bill).transpose()
}

pub async fn get_bill(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Bill>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        bill_cols!(),
        " FROM bills b JOIN vendors v ON v.id = b.vendor_id WHERE b.id = $1 FOR UPDATE OF b"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(bill).transpose()
}

pub async fn bill_id_by_external_ref(
    tx: &mut Tx,
    external_ref: &str,
) -> anyhow::Result<Option<Uuid>> {
    let row = sqlx::query("SELECT id FROM bills WHERE external_ref = $1 AND state <> 'void'")
        .bind(external_ref)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.map(|r| r.get("id")))
}

pub mod bill_list;

pub async fn list_bills(
    tx: &mut Tx,
    state: Option<State>,
    vendor_id: Option<Uuid>,
    invoice_key: Option<&str>,
    limit: i64,
) -> anyhow::Result<Vec<Bill>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        bill_cols!(),
        " FROM bills b JOIN vendors v ON v.id = b.vendor_id
         WHERE ($1::text IS NULL OR b.state = $1) AND ($2::uuid IS NULL OR b.vendor_id = $2)
           AND ($3::text IS NULL OR b.invoice_key = $3)
         ORDER BY b.received_at DESC, b.id LIMIT $4"
    ))
    .bind(state.map(State::as_str))
    .bind(vendor_id)
    .bind(invoice_key)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(bill).collect()
}

/// Bills a person has released that are not paid yet (state stays open
/// until payment settles): the ones a funding-withdrawal notice can
/// concern.
pub async fn released_unpaid_bills(tx: &mut Tx) -> anyhow::Result<Vec<Bill>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        bill_cols!(),
        " FROM bills b JOIN vendors v ON v.id = b.vendor_id
         WHERE b.state = 'open' AND b.released_at IS NOT NULL
         ORDER BY b.released_at, b.id"
    ))
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(bill).collect()
}

/// Open bills of one vendor dated strictly before `before_date` (excluding
/// `exclude_bill_id` when checking from an existing bill), oldest first.
pub async fn open_vendor_bills_before(
    tx: &mut Tx,
    vendor_id: Uuid,
    before_date: NaiveDate,
    exclude_bill_id: Option<Uuid>,
) -> anyhow::Result<Vec<(Uuid, String, i64, String)>> {
    let rows = sqlx::query(
        "SELECT id, invoice_number, amount_cents, currency
         FROM bills
         WHERE vendor_id = $1
           AND state = 'open'
           AND invoice_date < $2
           AND ($3::uuid IS NULL OR id <> $3)
         ORDER BY invoice_date ASC, id ASC",
    )
    .bind(vendor_id)
    .bind(before_date)
    .bind(exclude_bill_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get("id"),
                r.get("invoice_number"),
                r.get("amount_cents"),
                r.get("currency"),
            )
        })
        .collect())
}

pub async fn bill_lines(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Vec<Line>> {
    let rows = sqlx::query("SELECT description, amount_cents, account, quantity_micro, unit, unit_price_cents FROM bill_lines WHERE bill_id = $1 ORDER BY position")
        .bind(bill_id)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let micro: Option<i64> = r.get("quantity_micro");
            Line {
                description: r.get("description"),
                amount_cents: r.get("amount_cents"),
                account: r.get("account"),
                quantity: micro.map(payvy_domain::invoice_evidence::format_micro),
                unit: r.get("unit"),
                unit_price_cents: r.get("unit_price_cents"),
            }
        })
        .collect())
}

/// Workflow definitions by id, for evaluating many bills at once.
pub async fn workflows_by_id(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<(Uuid, Workflow)>> {
    let rows = sqlx::query("SELECT id, definition FROM workflows WHERE id = ANY($1)")
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
    rows.into_iter()
        .map(|r| Ok((r.get("id"), serde_json::from_value(r.get("definition"))?)))
        .collect()
}

/// Approvals and signals for these bills, keyed by bill.
pub async fn facts(
    tx: &mut Tx,
    bill_ids: &[Uuid],
) -> anyhow::Result<(Vec<(Uuid, Approval)>, Vec<(Uuid, Signal)>)> {
    let a = sqlx::query(
        "SELECT bill_id, step_id, actor, at FROM approvals WHERE bill_id = ANY($1) ORDER BY at",
    )
    .bind(bill_ids)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|r| {
        (
            r.get("bill_id"),
            Approval {
                step_id: r.get("step_id"),
                actor: r.get("actor"),
                at: r.get("at"),
            },
        )
    })
    .collect();
    let s = sqlx::query("SELECT bill_id, key, at FROM signals WHERE bill_id = ANY($1) ORDER BY at")
        .bind(bill_ids)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(|r| {
            (
                r.get("bill_id"),
                Signal {
                    key: r.get("key"),
                    at: r.get("at"),
                },
            )
        })
        .collect();
    Ok((a, s))
}

/// False if this person already approved this step.
pub async fn insert_approval(
    tx: &mut Tx,
    org_id: Uuid,
    bill_id: Uuid,
    step_id: &str,
    actor: &str,
    note: Option<&str>,
    at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let n = sqlx::query(
        "INSERT INTO approvals (id, org_id, bill_id, step_id, actor, note, at) VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (bill_id, step_id, actor) DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(bill_id)
    .bind(step_id)
    .bind(actor)
    .bind(note)
    .bind(at)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(n == 1)
}

pub async fn insert_signal(
    tx: &mut Tx,
    org_id: Uuid,
    bill_id: Uuid,
    key: &str,
    actor: &str,
    note: Option<&str>,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO signals (id, org_id, bill_id, key, actor, note, at) VALUES ($1, $2, $3, $4, $5, $6, $7)")
        .bind(Uuid::new_v4())
        .bind(org_id)
        .bind(bill_id)
        .bind(key)
        .bind(actor)
        .bind(note)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn release_bill(
    tx: &mut Tx,
    bill_id: Uuid,
    actor: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE bills SET released_vendor_card_id = NULL, released_at = $2, released_by = $3 WHERE id = $1")
        .bind(bill_id)
        .bind(at)
        .bind(actor)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Fills missing PO matching hints on a bill without ever overwriting a hint
/// that is already present.
pub async fn fill_bill_po_hints(
    tx: &mut Tx,
    bill_id: Uuid,
    po_reference: Option<&str>,
    service_address: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE bills \
         SET po_reference = COALESCE(po_reference, $2), \
             service_address = COALESCE(service_address, $3) \
         WHERE id = $1",
    )
    .bind(bill_id)
    .bind(po_reference)
    .bind(service_address)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Closes an open bill as rejected or void, with the reason.
pub async fn close_bill(
    tx: &mut Tx,
    bill_id: Uuid,
    state: State,
    reason: &str,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE bills SET state = $2, closed_reason = $3 WHERE id = $1")
        .bind(bill_id)
        .bind(state.as_str())
        .bind(reason)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The ledger hashes the memo. A changed memo after posting is a conflict.
pub async fn set_bill_memo(tx: &mut Tx, id: Uuid, memo: Option<&str>) -> anyhow::Result<()> {
    sqlx::query("UPDATE bills SET memo = $2 WHERE id = $1")
        .bind(id)
        .bind(memo)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn mark_paid(
    tx: &mut Tx,
    bill_id: Uuid,
    paid_on: NaiveDate,
    method: &str,
    reference: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE bills SET state = 'paid', paid_on = $2, paid_method = $3, paid_reference = $4 WHERE id = $1")
        .bind(bill_id)
        .bind(paid_on)
        .bind(method)
        .bind(reference)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

// ── Documents ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct Document {
    pub id: Uuid,
    pub sha256: String,
    pub content_type: String,
    pub size_bytes: i64,
    pub filename: String,
    #[serde(skip)]
    pub storage_key: String,
    pub source: String,
    pub status: String,
    pub bill_id: Option<Uuid>,
    pub credit_id: Option<Uuid>,
    pub receipt_charge_id: Option<Uuid>,
    pub email_id: Option<Uuid>,
    pub trashed_reason: Option<String>,
    pub received_at: DateTime<Utc>,
    pub created_by: String,
    /// None: not counted yet. 0: the file can't be read as a PDF.
    pub page_count: Option<i32>,
    /// The document this one was split from. It shares that document's
    /// original file (`storage_key`, `sha256`) and shows only its own pages.
    pub derived_from: Option<Uuid>,
    pub merged_into: Option<Uuid>,
    /// Set exactly when `source` is "portal": the vendor whose contact
    /// uploaded it. A hint the reading is checked against, never a match.
    pub portal_vendor_id: Option<Uuid>,
    /// Set exactly when `source` is "portal": the vendor contact who sent it.
    pub submitted_by_contact: Option<Uuid>,
    /// For a document converted from Word or Excel: the original's kind
    /// (`docx` or `xlsx`). All four original fields are set together.
    pub original_kind: Option<String>,
    pub original_sha256: Option<String>,
    pub original_filename: Option<String>,
    pub original_size_bytes: Option<i64>,
}

macro_rules! document_cols {
    () => {
        "id, sha256, content_type, size_bytes, filename, storage_key, source, status, bill_id, credit_id, receipt_charge_id, email_id, trashed_reason, received_at, created_by, page_count, derived_from, merged_into, portal_vendor_id, submitted_by_contact, original_kind, original_sha256, original_filename, original_size_bytes"
    };
}

fn document(r: &PgRow) -> Document {
    Document {
        id: r.get("id"),
        sha256: r.get("sha256"),
        content_type: r.get("content_type"),
        size_bytes: r.get("size_bytes"),
        filename: r.get("filename"),
        storage_key: r.get("storage_key"),
        source: r.get("source"),
        status: r.get("status"),
        bill_id: r.get("bill_id"),
        credit_id: r.get("credit_id"),
        receipt_charge_id: r.get("receipt_charge_id"),
        email_id: r.get("email_id"),
        trashed_reason: r.get("trashed_reason"),
        received_at: r.get("received_at"),
        created_by: r.get("created_by"),
        page_count: r.get("page_count"),
        derived_from: r.get("derived_from"),
        merged_into: r.get("merged_into"),
        portal_vendor_id: r.get("portal_vendor_id"),
        submitted_by_contact: r.get("submitted_by_contact"),
        original_kind: r.get("original_kind"),
        original_sha256: r.get("original_sha256"),
        original_filename: r.get("original_filename"),
        original_size_bytes: r.get("original_size_bytes"),
    }
}

/// The kept original of a converted document.
pub struct NewOriginal<'a> {
    pub kind: &'a str,
    pub sha256: &'a str,
    pub filename: &'a str,
    pub size_bytes: i64,
}

pub struct NewDocument<'a> {
    pub sha256: &'a str,
    pub content_type: &'a str,
    pub size_bytes: i64,
    pub filename: &'a str,
    pub storage_key: &'a str,
    pub source: &'a str,
    /// Set exactly when `source` is "email".
    pub email_id: Option<Uuid>,
    pub received_at: DateTime<Utc>,
    pub created_by: &'a str,
    /// Counted on arrival: 0 when the file can't be read as a PDF.
    pub page_count: Option<i32>,
}

/// The file that arrived with this hash. Documents split from it share the
/// hash and aren't counted: they are pages of the same file, not a second copy.
pub async fn document_by_hash(tx: &mut Tx, sha256: &str) -> anyhow::Result<Option<Document>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        document_cols!(),
        " FROM documents WHERE sha256 = $1 AND derived_from IS NULL"
    ))
    .bind(sha256)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(document))
}

/// The document a Word or Excel file became, by the original's hash.
/// Split documents share the original and aren't counted.
pub async fn document_by_original_hash(
    tx: &mut Tx,
    sha256: &str,
) -> anyhow::Result<Option<Document>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        document_cols!(),
        " FROM documents WHERE original_sha256 = $1 AND derived_from IS NULL"
    ))
    .bind(sha256)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(document))
}

/// Records the kept original on a document just inserted. Same transaction
/// as the insert.
pub async fn set_document_original(
    tx: &mut Tx,
    id: Uuid,
    original: &NewOriginal<'_>,
) -> anyhow::Result<Document> {
    let row = sqlx::query(concat!(
        "UPDATE documents SET original_kind = $2, original_sha256 = $3, original_filename = $4, original_size_bytes = $5 WHERE id = $1 RETURNING ",
        document_cols!()
    ))
    .bind(id)
    .bind(original.kind)
    .bind(original.sha256)
    .bind(original.filename)
    .bind(original.size_bytes)
    .fetch_one(&mut **tx)
    .await?;
    Ok(document(&row))
}

/// None if this organization already has the file (a concurrent upload won).
pub async fn insert_document(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewDocument<'_>,
) -> anyhow::Result<Option<Document>> {
    let row = sqlx::query(concat!(
        "INSERT INTO documents (id, org_id, sha256, content_type, size_bytes, filename, storage_key, source,
                                email_id, received_at, created_by, page_count)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         ON CONFLICT (org_id, sha256) WHERE derived_from IS NULL DO NOTHING RETURNING ",
        document_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(new.sha256)
    .bind(new.content_type)
    .bind(new.size_bytes)
    .bind(new.filename)
    .bind(new.storage_key)
    .bind(new.source)
    .bind(new.email_id)
    .bind(new.received_at)
    .bind(new.created_by)
    .bind(new.page_count)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(document))
}

/// [`insert_document`] with its converted original recorded in the same
/// insert. None when this organization already has the file: either the
/// PDF hash conflicted, or a simultaneous upload of the same original
/// won the original hash's unique index (the savepoint keeps the
/// transaction usable so the caller can answer "already here").
pub async fn insert_document_with_original(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewDocument<'_>,
    original: &NewOriginal<'_>,
) -> anyhow::Result<Option<Document>> {
    sqlx::query("SAVEPOINT doc_original_insert")
        .execute(&mut **tx)
        .await?;
    let res = sqlx::query(concat!(
        "INSERT INTO documents (id, org_id, sha256, content_type, size_bytes, filename, storage_key, source,
                                email_id, received_at, created_by, page_count,
                                original_kind, original_sha256, original_filename, original_size_bytes)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         ON CONFLICT (org_id, sha256) WHERE derived_from IS NULL DO NOTHING RETURNING ",
        document_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(new.sha256)
    .bind(new.content_type)
    .bind(new.size_bytes)
    .bind(new.filename)
    .bind(new.storage_key)
    .bind(new.source)
    .bind(new.email_id)
    .bind(new.received_at)
    .bind(new.created_by)
    .bind(new.page_count)
    .bind(original.kind)
    .bind(original.sha256)
    .bind(original.filename)
    .bind(original.size_bytes)
    .fetch_optional(&mut **tx)
    .await;
    match res {
        Ok(row) => {
            sqlx::query("RELEASE SAVEPOINT doc_original_insert")
                .execute(&mut **tx)
                .await?;
            Ok(row.as_ref().map(document))
        }
        Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23505") => {
            sqlx::query("ROLLBACK TO SAVEPOINT doc_original_insert")
                .execute(&mut **tx)
                .await?;
            sqlx::query("RELEASE SAVEPOINT doc_original_insert")
                .execute(&mut **tx)
                .await?;
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

/// Marks a document just received as uploaded through the vendor portal:
/// by `contact`, a contact of `vendor`. Same transaction as the insert.
pub async fn mark_portal_document(
    tx: &mut Tx,
    id: Uuid,
    vendor: Uuid,
    contact: Uuid,
) -> anyhow::Result<Document> {
    let row = sqlx::query(concat!(
        "UPDATE documents SET source = 'portal', portal_vendor_id = $2, submitted_by_contact = $3
          WHERE id = $1 AND source = 'upload' AND derived_from IS NULL RETURNING ",
        document_cols!()
    ))
    .bind(id)
    .bind(vendor)
    .bind(contact)
    .fetch_one(&mut **tx)
    .await?;
    Ok(document(&row))
}

/// A new document holding some pages of `source`: the same original file,
/// in the inbox, received when the source was. Its pages are its first
/// arrangement, written by the caller.
pub async fn insert_derived_document(
    tx: &mut Tx,
    org_id: Uuid,
    source: &Document,
    filename: &str,
    created_by: &str,
    page_count: Option<i32>,
) -> anyhow::Result<Document> {
    let row = sqlx::query(concat!(
        "INSERT INTO documents (id, org_id, sha256, content_type, size_bytes, filename, storage_key, source,
                                email_id, received_at, created_by, page_count, derived_from,
                                portal_vendor_id, submitted_by_contact,
                                original_kind, original_sha256, original_filename, original_size_bytes)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19) RETURNING ",
        document_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(&source.sha256)
    .bind(&source.content_type)
    .bind(source.size_bytes)
    .bind(filename)
    .bind(&source.storage_key)
    .bind(&source.source)
    .bind(source.email_id)
    .bind(source.received_at)
    .bind(created_by)
    .bind(page_count)
    .bind(source.id)
    .bind(source.portal_vendor_id)
    .bind(source.submitted_by_contact)
    .bind(&source.original_kind)
    .bind(&source.original_sha256)
    .bind(&source.original_filename)
    .bind(source.original_size_bytes)
    .fetch_one(&mut **tx)
    .await?;
    Ok(document(&row))
}

/// Documents split from this one, oldest first.
pub async fn derived_documents(tx: &mut Tx, source_id: Uuid) -> anyhow::Result<Vec<Document>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        document_cols!(),
        " FROM documents WHERE derived_from = $1 ORDER BY received_at, filename, id"
    ))
    .bind(source_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(document).collect())
}

/// Filenames by id, for naming where documents came from.
pub async fn document_filenames(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<(Uuid, String)>> {
    let rows = sqlx::query("SELECT id, filename FROM documents WHERE id = ANY($1)")
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("id"), r.get("filename")))
        .collect())
}

/// Moves a document between the inbox and split (every page moved to
/// other documents). Never for filing or trashing, which have their own.
pub async fn set_split(tx: &mut Tx, id: Uuid, split: bool) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE documents SET status = CASE WHEN $2 THEN 'split' ELSE 'inbox' END
         WHERE id = $1 AND bill_id IS NULL",
    )
    .bind(id)
    .bind(split)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Locks the document for the rest of the transaction.
pub async fn get_document(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Document>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        document_cols!(),
        " FROM documents WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(document))
}

/// Oldest first, so the inbox reads in arrival order.
pub async fn list_documents(
    tx: &mut Tx,
    status: &str,
    source: Option<&str>,
    limit: i64,
) -> anyhow::Result<Vec<Document>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        document_cols!(),
        " FROM documents WHERE (status = $1 OR ($1 = 'filed' AND status = 'supporting'))
            AND ($3::text IS NULL OR source = $3)
          ORDER BY received_at, id LIMIT $2"
    ))
    .bind(status)
    .bind(limit)
    .bind(source)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(document).collect())
}

pub async fn email_documents(tx: &mut Tx, email_id: Uuid) -> anyhow::Result<Vec<Document>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        document_cols!(),
        " FROM documents WHERE email_id = $1 ORDER BY filename, id"
    ))
    .bind(email_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(document).collect())
}

pub async fn bill_documents(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Vec<Document>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        document_cols!(),
        " FROM documents WHERE bill_id = $1
          ORDER BY id IS DISTINCT FROM COALESCE(
              (SELECT a.document_id FROM bills b JOIN document_arrangements a ON a.id = b.arrangement_id WHERE b.id = $1),
              (SELECT document_id FROM bill_arrivals WHERE bill_id = $1 ORDER BY seq LIMIT 1)
          ), received_at, id"
    ))
    .bind(bill_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(document).collect())
}

/// Whether any bill other than `bill_id` references `document_id` (filed as
/// `documents.bill_id`, stacked in `bill_arrivals`, or linked via `invoice_reviews`).
pub async fn document_shared_with_other_bill(
    tx: &mut Tx,
    document_id: Uuid,
    bill_id: Uuid,
) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT EXISTS(
            SELECT 1 FROM documents WHERE id = $1 AND bill_id IS NOT NULL AND bill_id <> $2
            UNION ALL
            SELECT 1 FROM bill_arrivals WHERE document_id = $1 AND bill_id <> $2
            UNION ALL
            SELECT 1 FROM invoice_reviews r
             JOIN bill_invoice_reviews b ON b.review_id = r.id AND b.org_id = r.org_id
             WHERE r.document_id = $1 AND b.bill_id <> $2
        ) AS shared",
    )
    .bind(document_id)
    .bind(bill_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("shared"))
}

/// Who uploaded the documents filed with these bills: (bill, actor).
pub async fn bill_uploaders(tx: &mut Tx, bill_ids: &[Uuid]) -> anyhow::Result<Vec<(Uuid, String)>> {
    let rows = sqlx::query(
        "SELECT bill_id, created_by FROM documents WHERE bill_id = ANY($1)
         UNION
         SELECT b.id, source.created_by FROM bills b
         JOIN document_arrangements a ON a.id = b.arrangement_id
         CROSS JOIN LATERAL jsonb_array_elements(a.pages) p
         JOIN documents source ON source.id = (p->'source'->>'document_id')::uuid
         WHERE b.id = ANY($1)
         ORDER BY 1, 2",
    )
    .bind(bill_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("bill_id"), r.get("created_by")))
        .collect())
}

// ── Approval rules ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct ApprovalRules {
    pub submitter_cannot_approve: bool,
    /// None until a person first changes a rule.
    pub updated_by: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// The organization's approval rules; all off when none were ever set.
pub async fn approval_rules(tx: &mut Tx) -> anyhow::Result<ApprovalRules> {
    let row = sqlx::query(
        "SELECT submitter_cannot_approve, updated_by, updated_at FROM approval_rules FOR SHARE",
    )
    .fetch_optional(&mut **tx)
    .await?;
    Ok(match row {
        Some(r) => ApprovalRules {
            submitter_cannot_approve: r.get("submitter_cannot_approve"),
            updated_by: Some(r.get("updated_by")),
            updated_at: Some(r.get("updated_at")),
        },
        None => ApprovalRules {
            submitter_cannot_approve: false,
            updated_by: None,
            updated_at: None,
        },
    })
}

pub async fn set_approval_rules(
    tx: &mut Tx,
    org_id: Uuid,
    submitter_cannot_approve: bool,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO approval_rules (org_id, submitter_cannot_approve, updated_by, updated_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id) DO UPDATE SET submitter_cannot_approve = $2, updated_by = $3, updated_at = $4",
    )
    .bind(org_id)
    .bind(submitter_cannot_approve)
    .bind(by)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn file_document(tx: &mut Tx, id: Uuid, bill_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("UPDATE documents SET status = 'filed', bill_id = $2 WHERE id = $1")
        .bind(id)
        .bind(bill_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A supporting upload remains available for an explicit reading if it is later used as an invoice.
pub async fn mark_supporting_upload(tx: &mut Tx, document_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("UPDATE documents SET supporting_upload = true WHERE id = $1")
        .bind(document_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Marks a document as vendor paperwork so it never enters the invoice inbox,
/// invoice stack, or background invoice reader.
pub async fn mark_vendor_document(tx: &mut Tx, document_id: Uuid) -> anyhow::Result<Document> {
    let row = sqlx::query(concat!(
        "UPDATE documents SET status = 'vendor_document', supporting_upload = true
         WHERE id = $1 RETURNING ",
        document_cols!()
    ))
    .bind(document_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(document(&row))
}

pub async fn trash_document(tx: &mut Tx, id: Uuid, reason: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE documents SET status = 'trashed', trashed_reason = $2 WHERE id = $1")
        .bind(id)
        .bind(reason)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

// ── Page arrangements ───────────────────────────────────────────────────────

/// Records how many pages a document's file has, the first time it is read.
pub async fn set_page_count(tx: &mut Tx, id: Uuid, page_count: i32) -> anyhow::Result<()> {
    sqlx::query("UPDATE documents SET page_count = $2 WHERE id = $1 AND page_count IS NULL")
        .bind(id)
        .bind(page_count)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// One version of a document's page arrangement. Never updated.
#[derive(Debug, Clone, Serialize)]
pub struct Arrangement {
    pub id: Uuid,
    pub document_id: Uuid,
    pub version: i32,
    pub pages: Vec<PageRef>,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    pub by_rule: bool,
}

macro_rules! arrangement_cols {
    () => {
        "id, document_id, version, pages, created_at, created_by, by_rule"
    };
}

fn arrangement(r: &PgRow) -> anyhow::Result<Arrangement> {
    let pages: serde_json::Value = r.get("pages");
    Ok(Arrangement {
        id: r.get("id"),
        document_id: r.get("document_id"),
        version: r.get("version"),
        pages: serde_json::from_value(pages)?,
        created_at: r.get("created_at"),
        created_by: r.get("created_by"),
        by_rule: r.get("by_rule"),
    })
}

/// The current arrangement of each of these documents; a document still in
/// its original order (version 0) is absent.
pub async fn latest_arrangements(
    tx: &mut Tx,
    document_ids: &[Uuid],
) -> anyhow::Result<Vec<Arrangement>> {
    let rows = sqlx::query(concat!(
        "SELECT DISTINCT ON (document_id) ",
        arrangement_cols!(),
        " FROM document_arrangements WHERE document_id = ANY($1) ORDER BY document_id, version DESC"
    ))
    .bind(document_ids)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(arrangement).collect()
}

/// Every version of a document's arrangement, newest first. Empty while it
/// is still the original (version 0).
pub async fn document_arrangements(
    tx: &mut Tx,
    document_id: Uuid,
) -> anyhow::Result<Vec<Arrangement>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        arrangement_cols!(),
        " FROM document_arrangements WHERE document_id = $1 ORDER BY version DESC"
    ))
    .bind(document_id)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(arrangement).collect()
}

pub async fn get_arrangement(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Arrangement>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        arrangement_cols!(),
        " FROM document_arrangements WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(arrangement).transpose()
}

pub async fn insert_arrangement(
    tx: &mut Tx,
    org_id: Uuid,
    document_id: Uuid,
    version: i32,
    pages: &[PageRef],
    at: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<Arrangement> {
    insert_arrangement_with_rule(tx, org_id, document_id, version, pages, at, by, false).await
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_arrangement_with_rule(
    tx: &mut Tx,
    org_id: Uuid,
    document_id: Uuid,
    version: i32,
    pages: &[PageRef],
    at: DateTime<Utc>,
    by: &str,
    by_rule: bool,
) -> anyhow::Result<Arrangement> {
    let row = sqlx::query(concat!(
        "INSERT INTO document_arrangements (id, org_id, document_id, version, pages, created_at, created_by, by_rule)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING ",
        arrangement_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(document_id)
    .bind(version)
    .bind(serde_json::to_value(pages)?)
    .bind(at)
    .bind(by)
    .bind(by_rule)
    .fetch_one(&mut **tx)
    .await?;
    arrangement(&row)
}

/// Moves a bill's pin to another arrangement of its document.
pub async fn pin_arrangement(
    tx: &mut Tx,
    bill_id: Uuid,
    arrangement_id: Uuid,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE bills SET arrangement_id = $2 WHERE id = $1")
        .bind(bill_id)
        .bind(arrangement_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

// ── Email ───────────────────────────────────────────────────────────────────

impl Store {
    /// The organization a live inbound token routes to. Outside any
    /// organization's transaction: the webhook doesn't know it yet.
    pub async fn org_for_inbound_token(&self, token: &str) -> anyhow::Result<Option<Uuid>> {
        let row = sqlx::query(
            "SELECT org_id FROM inbound_addresses WHERE token = $1 AND retired_at IS NULL",
        )
        .bind(token)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.get("org_id")))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct InboundAddress {
    pub token: String,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
}

// inbound_addresses has no row-level security, so these filter by org_id.
pub async fn live_inbound_address(
    tx: &mut Tx,
    org_id: Uuid,
) -> anyhow::Result<Option<InboundAddress>> {
    let row = sqlx::query(
        "SELECT token, created_at, created_by FROM inbound_addresses
         WHERE org_id = $1 AND retired_at IS NULL FOR UPDATE",
    )
    .bind(org_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| InboundAddress {
        token: r.get("token"),
        created_at: r.get("created_at"),
        created_by: r.get("created_by"),
    }))
}

/// Retires the organization's live address, if any, and makes `token` the
/// live one. False if the token is taken (a collision; pick another).
pub async fn replace_inbound_address(
    tx: &mut Tx,
    org_id: Uuid,
    token: &str,
    now: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<bool> {
    sqlx::query(
        "UPDATE inbound_addresses SET retired_at = $2 WHERE org_id = $1 AND retired_at IS NULL",
    )
    .bind(org_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    let done = sqlx::query(
        "INSERT INTO inbound_addresses (token, org_id, created_at, created_by) VALUES ($1, $2, $3, $4)
         ON CONFLICT (token) DO NOTHING",
    )
    .bind(token)
    .bind(org_id)
    .bind(now)
    .bind(by)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

#[derive(Debug, Clone, Serialize)]
pub struct Email {
    pub id: Uuid,
    pub message_id: Option<String>,
    pub raw_sha256: String,
    pub size_bytes: i64,
    #[serde(skip)]
    pub storage_key: String,
    pub recipient: Option<String>,
    pub from_address: Option<String>,
    pub from_name: Option<String>,
    pub subject: Option<String>,
    pub sent_at: Option<DateTime<Utc>>,
    pub authentication_results: Option<String>,
    pub skipped: serde_json::Value,
    pub received_at: DateTime<Utc>,
    pub created_by: String,
}

macro_rules! email_cols {
    () => {
        "id, message_id, raw_sha256, size_bytes, storage_key, recipient, from_address, from_name, subject, sent_at, authentication_results, skipped, received_at, created_by"
    };
}

fn email(r: &PgRow) -> Email {
    Email {
        id: r.get("id"),
        message_id: r.get("message_id"),
        raw_sha256: r.get("raw_sha256"),
        size_bytes: r.get("size_bytes"),
        storage_key: r.get("storage_key"),
        recipient: r.get("recipient"),
        from_address: r.get("from_address"),
        from_name: r.get("from_name"),
        subject: r.get("subject"),
        sent_at: r.get("sent_at"),
        authentication_results: r.get("authentication_results"),
        skipped: r.get("skipped"),
        received_at: r.get("received_at"),
        created_by: r.get("created_by"),
    }
}

pub struct NewEmail<'a> {
    pub id: Uuid,
    pub message_id: Option<&'a str>,
    pub raw_sha256: &'a str,
    pub size_bytes: i64,
    pub storage_key: &'a str,
    pub recipient: Option<&'a str>,
    pub from_address: Option<&'a str>,
    pub from_name: Option<&'a str>,
    pub subject: Option<&'a str>,
    pub sent_at: Option<DateTime<Utc>>,
    pub authentication_results: Option<&'a str>,
    pub received_at: DateTime<Utc>,
    pub created_by: &'a str,
}

/// The email already here with this Message-ID or these exact bytes.
pub async fn existing_email(
    tx: &mut Tx,
    message_id: Option<&str>,
    raw_sha256: &str,
) -> anyhow::Result<Option<Email>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        email_cols!(),
        " FROM emails WHERE raw_sha256 = $2 OR ($1::text IS NOT NULL AND message_id = $1) LIMIT 1"
    ))
    .bind(message_id)
    .bind(raw_sha256)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(email))
}

/// False if the email is already here (a concurrent delivery won).
pub async fn insert_email(tx: &mut Tx, org_id: Uuid, new: &NewEmail<'_>) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "INSERT INTO emails (id, org_id, message_id, raw_sha256, size_bytes, storage_key, recipient,
                             from_address, from_name, subject, sent_at, authentication_results,
                             received_at, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT DO NOTHING",
    )
    .bind(new.id)
    .bind(org_id)
    .bind(new.message_id)
    .bind(new.raw_sha256)
    .bind(new.size_bytes)
    .bind(new.storage_key)
    .bind(new.recipient)
    .bind(new.from_address)
    .bind(new.from_name)
    .bind(new.subject)
    .bind(new.sent_at)
    .bind(new.authentication_results)
    .bind(new.received_at)
    .bind(new.created_by)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

pub async fn set_email_skipped(
    tx: &mut Tx,
    id: Uuid,
    skipped: &serde_json::Value,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE emails SET skipped = $2 WHERE id = $1")
        .bind(id)
        .bind(skipped)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn get_email(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Email>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        email_cols!(),
        " FROM emails WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(email))
}

/// Newest first.
pub async fn list_emails(tx: &mut Tx, limit: i64) -> anyhow::Result<Vec<Email>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        email_cols!(),
        " FROM emails ORDER BY received_at DESC, id LIMIT $1"
    ))
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(email).collect())
}

// ── Extractions ─────────────────────────────────────────────────────────────

impl Store {
    /// Every organization, for background work that runs across them (each
    /// organization's own work still runs in its own transaction).
    pub async fn org_ids(&self) -> anyhow::Result<Vec<Uuid>> {
        let rows = sqlx::query("SELECT id FROM organizations ORDER BY id")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(|r| r.get("id")).collect())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Extraction {
    pub analysis: Option<serde_json::Value>,
    pub id: Uuid,
    pub document_id: Uuid,
    /// read or failed
    pub status: String,
    pub provider: String,
    pub model: String,
    /// What the model returned, as printed on the document.
    pub answer: Option<serde_json::Value>,
    pub draft: Option<serde_json::Value>,
    pub checks: Option<serde_json::Value>,
    pub vendor_match: Option<serde_json::Value>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    /// The document's page arrangement version when it was read.
    pub arrangement_version: i32,
    /// The invoices it found, when the file holds several and their pages
    /// checked out.
    pub invoices: Option<serde_json::Value>,
    /// Accepted per-page classifications (`[{page, kind}]`).
    pub page_kinds: Option<serde_json::Value>,
}

macro_rules! extraction_cols {
    () => {
        "id, document_id, status, provider, model, answer, draft, checks, vendor_match, error, created_at, created_by, arrangement_version, invoices, page_kinds, analysis"
    };
}

fn extraction(r: &PgRow) -> Extraction {
    Extraction {
        analysis: r.get("analysis"),
        id: r.get("id"),
        document_id: r.get("document_id"),
        status: r.get("status"),
        provider: r.get("provider"),
        model: r.get("model"),
        answer: r.get("answer"),
        draft: r.get("draft"),
        checks: r.get("checks"),
        vendor_match: r.get("vendor_match"),
        error: r.get("error"),
        created_at: r.get("created_at"),
        created_by: r.get("created_by"),
        arrangement_version: r.get("arrangement_version"),
        invoices: r.get("invoices"),
        page_kinds: r.get("page_kinds"),
    }
}

pub struct NewExtraction<'a> {
    pub document_id: Uuid,
    pub provider: &'a str,
    pub model: &'a str,
    /// Ok: the answer, draft, checks and vendor match. Err: what went wrong.
    pub outcome: Result<ExtractionRead<'a>, &'a str>,
    pub created_at: DateTime<Utc>,
    pub created_by: &'a str,
    pub arrangement_version: i32,
}

pub struct ExtractionRead<'a> {
    pub answer: &'a serde_json::Value,
    pub draft: &'a serde_json::Value,
    pub checks: &'a serde_json::Value,
    pub vendor_match: &'a serde_json::Value,
    /// Several invoices found in the file; None for one.
    pub invoices: Option<&'a serde_json::Value>,
    /// Accepted per-page classifications; None when empty or absent.
    pub page_kinds: Option<&'a serde_json::Value>,
}

pub async fn insert_extraction(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewExtraction<'_>,
) -> anyhow::Result<Extraction> {
    let (status, read, error) = match &new.outcome {
        Ok(r) => ("read", Some(r), None),
        Err(e) => ("failed", None, Some(*e)),
    };
    let row = sqlx::query(concat!(
        "INSERT INTO extractions (id, org_id, document_id, status, provider, model, answer, draft, checks,
                                  vendor_match, error, created_at, created_by, arrangement_version, invoices, page_kinds)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16) RETURNING ",
        extraction_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(new.document_id)
    .bind(status)
    .bind(new.provider)
    .bind(new.model)
    .bind(read.map(|r| r.answer))
    .bind(read.map(|r| r.draft))
    .bind(read.map(|r| r.checks))
    .bind(read.map(|r| r.vendor_match))
    .bind(error)
    .bind(new.created_at)
    .bind(new.created_by)
    .bind(new.arrangement_version)
    .bind(read.and_then(|r| r.invoices))
    .bind(read.and_then(|r| r.page_kinds))
    .fetch_one(&mut **tx)
    .await?;
    Ok(extraction(&row))
}

/// Stamps an extraction's `arrangement_version` to a newer version after a
/// vendor page rule hid pages while a clean reading stands.
pub async fn stamp_extraction_arrangement_version(
    tx: &mut Tx,
    id: Uuid,
    arrangement_version: i32,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE extractions SET arrangement_version = $2 WHERE id = $1")
        .bind(id)
        .bind(arrangement_version)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Updates an extraction's vendor match and checks after a marker (or vendor
/// teaching) re-checks an unmatched inbox document without a new model call.
pub async fn update_extraction_vendor_match(
    tx: &mut Tx,
    id: Uuid,
    vendor_match: &serde_json::Value,
    checks: &serde_json::Value,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE extractions SET vendor_match = $2, checks = $3 WHERE id = $1")
        .bind(id)
        .bind(vendor_match)
        .bind(checks)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Latest `read` extractions for inbox documents whose vendor has not matched
/// yet, oldest document first. Used when a new vendor marker is added to
/// re-check waiting documents without calling the model again.
pub async fn unmatched_inbox_extractions(tx: &mut Tx) -> anyhow::Result<Vec<Extraction>> {
    let rows = sqlx::query(
        "SELECT e.id, e.document_id, e.status, e.provider, e.model, e.answer, e.draft, e.checks,
                e.vendor_match, e.error, e.created_at, e.created_by, e.arrangement_version,
                e.invoices, e.page_kinds, e.analysis
         FROM documents d
         JOIN LATERAL (
             SELECT * FROM extractions e2
             WHERE e2.document_id = d.id
             ORDER BY e2.created_at DESC, e2.id
             LIMIT 1
         ) e ON true
         WHERE d.status = 'inbox'
           AND d.bill_id IS NULL
           AND d.credit_id IS NULL
           AND d.receipt_charge_id IS NULL
           AND e.status = 'read'
           AND COALESCE(e.vendor_match->>'result', '') <> 'matched'
           AND COALESCE(e.analysis->>'stale', 'false') <> 'true'
         ORDER BY d.received_at ASC, d.id ASC
         LIMIT 500",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(extraction).collect())
}

pub async fn get_extraction(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Extraction>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        extraction_cols!(),
        " FROM extractions WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(extraction))
}

/// Newest first.
pub async fn document_extractions(
    tx: &mut Tx,
    document_id: Uuid,
) -> anyhow::Result<Vec<Extraction>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        extraction_cols!(),
        " FROM extractions WHERE document_id = $1 ORDER BY created_at DESC, id"
    ))
    .bind(document_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(extraction).collect())
}

/// The newest reading of each of these documents (documents never read are
/// absent), for lists that show what was read at a glance.
pub async fn latest_extractions(
    tx: &mut Tx,
    document_ids: &[Uuid],
) -> anyhow::Result<Vec<Extraction>> {
    let rows = sqlx::query(concat!(
        "SELECT DISTINCT ON (document_id) ",
        extraction_cols!(),
        " FROM extractions WHERE document_id = ANY($1) ORDER BY document_id, created_at DESC, id"
    ))
    .bind(document_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(extraction).collect())
}

/// One inbox document queued for the background reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentToExtract {
    pub id: Uuid,
    /// True when a vendor page rule hid pages after a non-clean reading, so
    /// the document needs one re-read (`again: true`) at the new arrangement.
    pub again: bool,
}

/// Inbox documents no model has read yet, plus documents whose latest
/// arrangement was created by a vendor page rule and has not been read at
/// that version yet, oldest first. A document that failed `max_failures`
/// times is left for a person; after a failure it waits `retry_after` before
/// the next try.
pub async fn documents_to_extract(
    tx: &mut Tx,
    now: DateTime<Utc>,
    retry_after: chrono::Duration,
    max_failures: i64,
    limit: i64,
    received_since: Option<DateTime<Utc>>,
) -> anyhow::Result<Vec<DocumentToExtract>> {
    let rows = sqlx::query(
        "SELECT d.id, (x.reads > 0) AS again FROM documents d
         LEFT JOIN LATERAL (
             SELECT count(*) FILTER (WHERE e.status = 'read') AS reads,
                    count(*) FILTER (WHERE e.status = 'failed') AS failures,
                    max(e.created_at) FILTER (WHERE e.status = 'failed') AS last_failed,
                    max(e.arrangement_version) FILTER (WHERE e.status = 'read') AS max_read_version
             FROM extractions e WHERE e.document_id = d.id
         ) x ON true
         LEFT JOIN LATERAL (
             SELECT a.version, a.by_rule
             FROM document_arrangements a
             WHERE a.document_id = d.id
             ORDER BY a.version DESC
             LIMIT 1
         ) a ON true
         WHERE d.status = 'inbox' AND NOT d.supporting_upload
           AND x.failures < $3
           AND (x.last_failed IS NULL OR x.last_failed < $1 - $2)
           AND ($5::timestamptz IS NULL OR d.received_at >= $5)
           AND (
               x.reads = 0
               OR (a.by_rule IS TRUE AND COALESCE(x.max_read_version, -1) < a.version)
           )
         ORDER BY d.received_at, d.id LIMIT $4",
    )
    .bind(now)
    .bind(retry_after)
    .bind(max_failures)
    .bind(limit)
    .bind(received_since)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| DocumentToExtract {
            id: r.get("id"),
            again: r.get("again"),
        })
        .collect())
}

// ── Vendor page rules ───────────────────────────────────────────────────────

/// A person-configured rule that hides pages of a given kind on files matched
/// to a vendor.
#[derive(Debug, Clone, Serialize)]
pub struct VendorPageRule {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub page_kind: String,
    pub status: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub retired_by: Option<String>,
    pub retired_at: Option<DateTime<Utc>>,
}

macro_rules! vendor_page_rule_cols {
    () => {
        "id, vendor_id, page_kind, status, created_by, created_at, retired_by, retired_at"
    };
}

fn vendor_page_rule(r: &PgRow) -> VendorPageRule {
    VendorPageRule {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        page_kind: r.get("page_kind"),
        status: r.get("status"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        retired_by: r.get("retired_by"),
        retired_at: r.get("retired_at"),
    }
}

/// Active page rules for a vendor, oldest first.
pub async fn active_vendor_page_rules(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<VendorPageRule>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        vendor_page_rule_cols!(),
        " FROM vendor_page_rules WHERE vendor_id = $1 AND status = 'active' ORDER BY created_at, page_kind"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(vendor_page_rule).collect())
}

pub async fn get_vendor_page_rule(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<VendorPageRule>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        vendor_page_rule_cols!(),
        " FROM vendor_page_rules WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor_page_rule))
}

/// Inserts an active vendor page rule. Returns `None` if an active rule for
/// `(vendor_id, page_kind)` already exists.
pub async fn insert_vendor_page_rule(
    tx: &mut Tx,
    org_id: Uuid,
    vendor_id: Uuid,
    page_kind: &str,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<VendorPageRule>> {
    let row = sqlx::query(concat!(
        "INSERT INTO vendor_page_rules (id, org_id, vendor_id, page_kind, status, created_by, created_at)
         VALUES ($1, $2, $3, $4, 'active', $5, $6)
         ON CONFLICT (org_id, vendor_id, page_kind) WHERE status = 'active' DO NOTHING
         RETURNING ",
        vendor_page_rule_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(vendor_id)
    .bind(page_kind)
    .bind(by)
    .bind(at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor_page_rule))
}

/// Retires an active vendor page rule. Returns `None` if it does not exist or
/// is already retired.
pub async fn retire_vendor_page_rule(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<VendorPageRule>> {
    let row = sqlx::query(concat!(
        "UPDATE vendor_page_rules
         SET status = 'retired', retired_by = $2, retired_at = $3
         WHERE id = $1 AND status = 'active'
         RETURNING ",
        vendor_page_rule_cols!()
    ))
    .bind(id)
    .bind(by)
    .bind(at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor_page_rule))
}

#[derive(Debug, Clone, Serialize)]
pub struct VendorMarker {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub quote: String,
    pub key: String,
    pub document_id: Uuid,
    pub page: Option<i32>,
    pub source: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub retired_by: Option<String>,
    pub retired_at: Option<DateTime<Utc>>,
    pub retired_reason: Option<String>,
}

pub struct NewVendorMarker<'a> {
    pub vendor_id: Uuid,
    pub quote: &'a str,
    pub key: &'a str,
    pub document_id: Uuid,
    pub page: Option<i32>,
    pub source: &'a str,
    pub created_by: &'a str,
    pub created_at: DateTime<Utc>,
}

macro_rules! vendor_marker_cols {
    () => {
        "id, vendor_id, quote, key, document_id, page, source, created_by, created_at, retired_by, retired_at, retired_reason"
    };
}

fn vendor_marker(r: &PgRow) -> VendorMarker {
    VendorMarker {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        quote: r.get("quote"),
        key: r.get("key"),
        document_id: r.get("document_id"),
        page: r.get("page"),
        source: r.get("source"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        retired_by: r.get("retired_by"),
        retired_at: r.get("retired_at"),
        retired_reason: r.get("retired_reason"),
    }
}

pub async fn lock_vendor_marker(tx: &mut Tx, org: Uuid, key: &str) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("payvy.vendor_marker.{org}.{key}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Lists vendor markers for one vendor (or the whole company when `vendor_id`
/// is `None`), oldest first.
pub async fn list_vendor_markers(
    tx: &mut Tx,
    vendor_id: Option<Uuid>,
    include_retired: bool,
) -> anyhow::Result<Vec<VendorMarker>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        vendor_marker_cols!(),
        " FROM vendor_markers
          WHERE ($1::uuid IS NULL OR vendor_id = $1)
            AND ($2::bool OR retired_at IS NULL)
          ORDER BY created_at, id"
    ))
    .bind(vendor_id)
    .bind(include_retired)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(vendor_marker).collect())
}

pub async fn live_vendor_marker_by_key(
    tx: &mut Tx,
    key: &str,
) -> anyhow::Result<Option<VendorMarker>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        vendor_marker_cols!(),
        " FROM vendor_markers WHERE key = $1 AND retired_at IS NULL"
    ))
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor_marker))
}

pub async fn get_vendor_marker(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<VendorMarker>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        vendor_marker_cols!(),
        " FROM vendor_markers WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor_marker))
}

/// Inserts a live vendor marker. Returns `None` if a live marker with the same
/// `(org_id, key)` already exists.
pub async fn insert_vendor_marker(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewVendorMarker<'_>,
) -> anyhow::Result<Option<VendorMarker>> {
    let row = sqlx::query(concat!(
        "INSERT INTO vendor_markers
             (id, org_id, vendor_id, quote, key, document_id, page, source, created_by, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT (org_id, key) WHERE retired_at IS NULL DO NOTHING
         RETURNING ",
        vendor_marker_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(new.vendor_id)
    .bind(new.quote)
    .bind(new.key)
    .bind(new.document_id)
    .bind(new.page)
    .bind(new.source)
    .bind(new.created_by)
    .bind(new.created_at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor_marker))
}

/// Retires a live vendor marker. Returns `None` if it does not exist or is
/// already retired.
pub async fn retire_vendor_marker(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    at: DateTime<Utc>,
    reason: &str,
) -> anyhow::Result<Option<VendorMarker>> {
    let row = sqlx::query(concat!(
        "UPDATE vendor_markers
         SET retired_by = $2, retired_at = $3, retired_reason = $4
         WHERE id = $1 AND retired_at IS NULL
         RETURNING ",
        vendor_marker_cols!()
    ))
    .bind(id)
    .bind(by)
    .bind(at)
    .bind(reason)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(vendor_marker))
}

/// Every vendor with its email and account numbers, for matching.
pub async fn vendor_candidates(
    tx: &mut Tx,
) -> anyhow::Result<Vec<payvy_domain::extraction::Candidate<Uuid>>> {
    let rows = sqlx::query(
        "SELECT v.id, v.name, v.email,
                coalesce(array_agg(a.account_number) FILTER (WHERE a.id IS NOT NULL), '{}') AS accounts
         FROM vendors v LEFT JOIN vendor_accounts a ON a.vendor_id = v.id
         GROUP BY v.id ORDER BY v.id",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| payvy_domain::extraction::Candidate {
            id: r.get("id"),
            name: r.get("name"),
            email: r.get("email"),
            account_numbers: r.get("accounts"),
        })
        .collect())
}

/// A live bill from this vendor with this invoice key.
pub async fn bill_with_invoice_key(
    tx: &mut Tx,
    vendor_id: Uuid,
    invoice_key: &str,
) -> anyhow::Result<Option<Uuid>> {
    let row = sqlx::query(
        "SELECT id FROM bills WHERE vendor_id = $1 AND invoice_key = $2 AND state <> 'void'",
    )
    .bind(vendor_id)
    .bind(invoice_key)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| r.get("id")))
}

// ── Paying through the customer's bank ──────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct BankConnection {
    pub id: Uuid,
    pub provider: String,
    pub environment: String,
    pub mode: String,
    pub account_id: String,
    pub account_name: String,
    #[serde(skip)]
    pub token_sealed: Vec<u8>,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    pub retired_at: Option<DateTime<Utc>>,
    /// Mercury's id for the webhook Payvy registered, if it has one.
    pub webhook_id: Option<String>,
    #[serde(skip)]
    pub webhook_secret_sealed: Option<Vec<u8>>,
    /// The company's default paying bank (at most one, always live and
    /// paying): what pays a vendor with no preferred bank.
    pub is_default: bool,
}

macro_rules! connection_cols {
    () => {
        "id, provider, environment, mode, account_id, account_name, token_sealed, created_at, created_by, retired_at,
         webhook_id, webhook_secret_sealed, is_default"
    };
}

fn connection(r: &PgRow) -> BankConnection {
    BankConnection {
        id: r.get("id"),
        provider: r.get("provider"),
        environment: r.get("environment"),
        mode: r.get("mode"),
        account_id: r.get("account_id"),
        account_name: r.get("account_name"),
        token_sealed: r.get("token_sealed"),
        created_at: r.get("created_at"),
        created_by: r.get("created_by"),
        retired_at: r.get("retired_at"),
        webhook_id: r.get("webhook_id"),
        webhook_secret_sealed: r.get("webhook_secret_sealed"),
        is_default: r.get("is_default"),
    }
}

/// Reseal a connection's token in place (same row, same account), and
/// change how payments are sent when a new mode came with it. Payees
/// and cards on file key off this row, so they keep applying.
pub async fn update_connection_token(
    tx: &mut Tx,
    id: Uuid,
    token_sealed: &[u8],
    mode: &str,
) -> anyhow::Result<Option<BankConnection>> {
    sqlx::query("UPDATE bank_connections SET token_sealed = $2, mode = $3 WHERE id = $1")
        .bind(id)
        .bind(token_sealed)
        .bind(mode)
        .execute(&mut **tx)
        .await?;
    get_connection(tx, id).await
}

/// (accepted payees, active cards) that stop applying if this
/// connection is retired and replaced by a new row.
pub async fn connection_dependents(tx: &mut Tx, connection_id: Uuid) -> anyhow::Result<(i64, i64)> {
    let payees: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM vendor_payees WHERE connection_id = $1 AND status = 'active'",
    )
    .bind(connection_id)
    .fetch_one(&mut **tx)
    .await?;
    let cards: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM vendor_cards WHERE connection_id = $1 AND status = 'active'",
    )
    .bind(connection_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok((payees, cards))
}

pub async fn set_connection_webhook(
    tx: &mut Tx,
    id: Uuid,
    webhook_id: &str,
    secret_sealed: &[u8],
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE bank_connections SET webhook_id = $2, webhook_secret_sealed = $3 WHERE id = $1",
    )
    .bind(id)
    .bind(webhook_id)
    .bind(secret_sealed)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Payments a Mercury transaction event may be about: the one with that
/// transaction, and any on the connection still waiting for theirs (an
/// approved request becomes a transaction Payvy hasn't seen yet).
pub async fn payments_for_transaction(
    tx: &mut Tx,
    connection_id: Uuid,
    transaction_id: &str,
) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT id FROM payments WHERE connection_id = $1
           AND nacha_batch_id IS NULL
           AND (transaction_id = $2
                OR (transaction_id IS NULL
                    AND status IN ('submitting', 'awaiting_bank_approval', 'pending')))
         ORDER BY created_at",
    )
    .bind(connection_id)
    .bind(transaction_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(|r| r.get("id")).collect())
}

pub struct NewConnection<'a> {
    pub id: Uuid,
    pub provider: &'a str,
    pub environment: &'a str,
    pub mode: &'a str,
    pub account_id: &'a str,
    pub account_name: &'a str,
    pub token_sealed: &'a [u8],
    pub created_at: DateTime<Utc>,
    pub created_by: &'a str,
}

/// Every live paying connection (anything but read-only), the default
/// first, then oldest first. A company may have several (#242).
pub async fn live_paying_connections(tx: &mut Tx) -> anyhow::Result<Vec<BankConnection>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM bank_connections WHERE retired_at IS NULL AND mode <> 'read_only'
          ORDER BY is_default DESC, created_at, id"
    ))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(connection).collect())
}

/// The company's default paying connection, if it has one.
pub async fn default_paying_connection(tx: &mut Tx) -> anyhow::Result<Option<BankConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM bank_connections WHERE is_default"
    ))
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

/// A live paying connection by id; None when it is retired, read-only or
/// unknown.
pub async fn live_paying_connection_by_id(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<BankConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM bank_connections WHERE id = $1 AND retired_at IS NULL AND mode <> 'read_only'"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

/// The live paying connection to this very account, if any: connecting it
/// again replaces that row rather than adding a second.
pub async fn live_paying_for_account(
    tx: &mut Tx,
    provider: &str,
    environment: &str,
    account_id: &str,
) -> anyhow::Result<Option<BankConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM bank_connections WHERE retired_at IS NULL AND mode <> 'read_only'
            AND provider = $1 AND environment = $2 AND account_id = $3"
    ))
    .bind(provider)
    .bind(environment)
    .bind(account_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

/// The live paying connection of one provider, oldest first (Ramp keeps
/// one: a new grant replaces it).
pub async fn live_paying_of_provider(
    tx: &mut Tx,
    provider: &str,
) -> anyhow::Result<Option<BankConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM bank_connections WHERE retired_at IS NULL AND mode <> 'read_only' AND provider = $1
          ORDER BY created_at, id LIMIT 1"
    ))
    .bind(provider)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

/// Makes `id` (a live paying connection) the company's default. False when
/// it already is, or isn't live and paying.
pub async fn set_default_connection(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let target: Option<bool> = sqlx::query_scalar(
        "SELECT is_default FROM bank_connections
          WHERE id = $1 AND retired_at IS NULL AND mode <> 'read_only' FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    if target != Some(false) {
        return Ok(false);
    }
    sqlx::query("UPDATE bank_connections SET is_default = false WHERE is_default")
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE bank_connections SET is_default = true WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(true)
}

/// Every live connection, paying and read-only, oldest first.
pub async fn live_connections(tx: &mut Tx) -> anyhow::Result<Vec<BankConnection>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM bank_connections WHERE retired_at IS NULL ORDER BY created_at, id"
    ))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(connection).collect())
}

/// The live read-only connection for a provider (e.g. Rho), if any.
pub async fn live_read_connection(
    tx: &mut Tx,
    provider: &str,
) -> anyhow::Result<Option<BankConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM bank_connections WHERE retired_at IS NULL AND mode = 'read_only' AND provider = $1"
    ))
    .bind(provider)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

pub async fn get_connection(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<BankConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM bank_connections WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

/// Retires one live connection by id, if it is still live. It stops being
/// the default, and vendors that preferred it go back to the default.
pub async fn retire_connection_by_id(
    tx: &mut Tx,
    id: Uuid,
    at: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<bool> {
    Ok(retire_connection(tx, id, at, by).await?.0)
}

/// [`retire_connection_by_id`], also returning the vendors whose preferred
/// bank it was (now cleared).
pub async fn retire_connection(
    tx: &mut Tx,
    id: Uuid,
    at: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<(bool, Vec<Uuid>)> {
    let done = sqlx::query(
        "UPDATE bank_connections SET retired_at = $1, retired_by = $2, is_default = false
          WHERE retired_at IS NULL AND id = $3",
    )
    .bind(at)
    .bind(by)
    .bind(id)
    .execute(&mut **tx)
    .await?;
    let cleared: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE vendors SET preferred_connection_id = NULL
          WHERE preferred_connection_id = $1 RETURNING id",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    Ok((done.rows_affected() > 0, cleared))
}

pub async fn insert_connection(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewConnection<'_>,
) -> anyhow::Result<BankConnection> {
    let row = sqlx::query(concat!(
        "INSERT INTO bank_connections (id, org_id, provider, environment, mode, account_id, account_name,
                                       token_sealed, created_at, created_by, is_default)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10,
                 $5 <> 'read_only' AND NOT EXISTS (SELECT FROM bank_connections WHERE is_default))
         RETURNING ",
        connection_cols!()
    ))
    .bind(new.id)
    .bind(org_id)
    .bind(new.provider)
    .bind(new.environment)
    .bind(new.mode)
    .bind(new.account_id)
    .bind(new.account_name)
    .bind(new.token_sealed)
    .bind(new.created_at)
    .bind(new.created_by)
    .fetch_one(&mut **tx)
    .await?;
    Ok(connection(&row))
}

#[derive(Debug, Clone, Serialize)]
pub struct Payee {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub connection_id: Uuid,
    pub recipient_id: String,
    pub recipient_name: String,
    pub instrument_id: Option<Uuid>,
    pub instrument_fingerprint: Option<String>,
    /// The bank's fingerprint of the destination a person accepted
    /// (Airwallex); release refuses when the beneficiary no longer has it.
    pub destination_fingerprint: Option<String>,
    pub method: String,
    pub destination: String,
    pub status: String,
    pub reason: Option<String>,
    pub proposed_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub originated_by: Option<String>,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl Payee {
    /// The actor this proposal came from: the inviter for completed
    /// invitations, otherwise the caller who proposed it.
    pub fn origin(&self) -> &str {
        self.originated_by.as_deref().unwrap_or(&self.proposed_by)
    }
}

macro_rules! payee_cols {
    () => {
        "id, vendor_id, connection_id, recipient_id, recipient_name, instrument_id, instrument_fingerprint, destination_fingerprint, method, destination, status, reason, proposed_by, originated_by, decided_by, decided_at, created_at"
    };
}

fn payee(r: &PgRow) -> Payee {
    Payee {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        connection_id: r.get("connection_id"),
        recipient_id: r.get("recipient_id"),
        recipient_name: r.get("recipient_name"),
        instrument_id: r.get("instrument_id"),
        instrument_fingerprint: r.get("instrument_fingerprint"),
        destination_fingerprint: r.get("destination_fingerprint"),
        method: r.get("method"),
        destination: r.get("destination"),
        status: r.get("status"),
        reason: r.get("reason"),
        proposed_by: r.get("proposed_by"),
        originated_by: r.get("originated_by"),
        decided_by: r.get("decided_by"),
        decided_at: r.get("decided_at"),
        created_at: r.get("created_at"),
    }
}

pub struct NewPayee<'a> {
    pub vendor_id: Uuid,
    pub connection_id: Uuid,
    pub recipient_id: &'a str,
    pub recipient_name: &'a str,
    pub method: &'a str,
    pub destination: &'a str,
    pub reason: Option<&'a str>,
    pub proposed_by: &'a str,
    pub originated_by: Option<&'a str>,
    pub created_at: DateTime<Utc>,
}

pub async fn insert_payee_proposal(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewPayee<'_>,
) -> anyhow::Result<Payee> {
    let row = sqlx::query(concat!(
        "INSERT INTO vendor_payees (id, org_id, vendor_id, connection_id, recipient_id, recipient_name, method,
                                    destination, status, reason, proposed_by, originated_by, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'proposed', $9, $10, $11, $12) RETURNING ",
        payee_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(new.vendor_id)
    .bind(new.connection_id)
    .bind(new.recipient_id)
    .bind(new.recipient_name)
    .bind(new.method)
    .bind(new.destination)
    .bind(new.reason)
    .bind(new.proposed_by)
    .bind(new.originated_by)
    .bind(new.created_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(payee(&row))
}

/// Locks the payee for the rest of the transaction.
pub async fn get_payee(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Payee>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        payee_cols!(),
        " FROM vendor_payees WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(payee))
}

/// The active payee and open proposals, active first.
pub async fn vendor_payees(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<Vec<Payee>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        payee_cols!(),
        " FROM vendor_payees WHERE vendor_id = $1 AND status IN ('active', 'proposed')
          ORDER BY status = 'active' DESC, created_at"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(payee).collect())
}

/// The vendor's accepted payee on one connection.
pub async fn active_payee_on(
    tx: &mut Tx,
    vendor_id: Uuid,
    connection_id: Uuid,
) -> anyhow::Result<Option<Payee>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        payee_cols!(),
        " FROM vendor_payees WHERE vendor_id = $1 AND connection_id = $2 AND status = 'active'"
    ))
    .bind(vendor_id)
    .bind(connection_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(payee))
}

/// The vendor's accepted payees on live paying connections, one per
/// connection: the default bank's first, then by connection age. A payee
/// on a retired connection no longer applies and is left out.
pub async fn active_payees(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<Vec<Payee>> {
    let rows = sqlx::query(
        "SELECT p.id, p.vendor_id, p.connection_id, p.recipient_id, p.recipient_name, p.instrument_id,
                p.instrument_fingerprint, p.destination_fingerprint, p.method, p.destination, p.status,
                p.reason, p.proposed_by, p.originated_by, p.decided_by, p.decided_at, p.created_at
           FROM vendor_payees p
           JOIN bank_connections c ON c.id = p.connection_id
                AND c.retired_at IS NULL AND c.mode <> 'read_only'
          WHERE p.vendor_id = $1 AND p.status = 'active'
          ORDER BY c.is_default DESC, c.created_at, c.id",
    )
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(payee).collect())
}

/// For these vendors, set-based: name and preferred bank.
pub async fn vendors_preferred_connections(
    tx: &mut Tx,
    vendor_ids: &[Uuid],
) -> anyhow::Result<Vec<(Uuid, String, Option<Uuid>)>> {
    Ok(
        sqlx::query_as("SELECT id, name, preferred_connection_id FROM vendors WHERE id = ANY($1)")
            .bind(vendor_ids)
            .fetch_all(&mut **tx)
            .await?,
    )
}

/// For these vendors, set-based: (vendor, connection) of every accepted
/// payee at a live paying connection.
pub async fn active_payee_connections(
    tx: &mut Tx,
    vendor_ids: &[Uuid],
) -> anyhow::Result<Vec<(Uuid, Uuid)>> {
    Ok(sqlx::query_as(
        "SELECT p.vendor_id, p.connection_id
           FROM vendor_payees p
           JOIN bank_connections c ON c.id = p.connection_id
                AND c.retired_at IS NULL AND c.mode <> 'read_only'
          WHERE p.vendor_id = ANY($1) AND p.status = 'active'",
    )
    .bind(vendor_ids)
    .fetch_all(&mut **tx)
    .await?)
}

/// The bank this vendor prefers to be paid through, if set.
pub async fn vendor_preferred_connection(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT preferred_connection_id FROM vendors WHERE id = $1",
    )
    .bind(vendor_id)
    .fetch_optional(&mut **tx)
    .await?
    .flatten())
}

/// Sets or clears the vendor's preferred bank. False when nothing changed.
pub async fn set_vendor_preferred_connection(
    tx: &mut Tx,
    vendor_id: Uuid,
    connection_id: Option<Uuid>,
) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "UPDATE vendors SET preferred_connection_id = $2
          WHERE id = $1 AND preferred_connection_id IS DISTINCT FROM $2",
    )
    .bind(vendor_id)
    .bind(connection_id)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Accepts (superseding the vendor's active payee on the same connection,
/// and only there) or declines a proposal.
pub async fn decide_payee(
    tx: &mut Tx,
    id: Uuid,
    vendor_id: Uuid,
    accept: bool,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    if accept {
        sqlx::query(
            "UPDATE vendor_payees SET status = 'superseded'
              WHERE vendor_id = $1 AND status = 'active'
                AND connection_id = (SELECT connection_id FROM vendor_payees WHERE id = $2)",
        )
        .bind(vendor_id)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query(
        "UPDATE vendor_payees SET status = $2, decided_by = $3, decided_at = $4 WHERE id = $1",
    )
    .bind(id)
    .bind(if accept { "active" } else { "declined" })
    .bind(by)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct PaymentRow {
    pub id: Uuid,
    pub bill_id: Uuid,
    pub connection_id: Uuid,
    pub payee_id: Uuid,
    pub amount_cents: Cents,
    pub method: String,
    pub idempotency_key: String,
    pub status: String,
    pub request_id: Option<String>,
    pub transaction_id: Option<String>,
    pub failure: Option<String>,
    pub link: Option<String>,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    pub updated_at: DateTime<Utc>,
    pub checked_at: DateTime<Utc>,
    /// The payment group this row is one bill's share of, when several
    /// bills were paid as one bank payment.
    pub group_id: Option<Uuid>,
    /// The NACHA export batch this row belongs to, when paid by batch file.
    pub nacha_batch_id: Option<Uuid>,
}

macro_rules! payment_cols {
    () => {
        "id, bill_id, connection_id, payee_id, amount_cents, method, idempotency_key, status, request_id, transaction_id, failure, link, created_at, created_by, updated_at, checked_at, group_id, nacha_batch_id"
    };
}

fn payment(r: &PgRow) -> PaymentRow {
    PaymentRow {
        id: r.get("id"),
        bill_id: r.get("bill_id"),
        connection_id: r.get("connection_id"),
        payee_id: r.get("payee_id"),
        amount_cents: r.get("amount_cents"),
        method: r.get("method"),
        idempotency_key: r.get("idempotency_key"),
        status: r.get("status"),
        request_id: r.get("request_id"),
        transaction_id: r.get("transaction_id"),
        failure: r.get("failure"),
        link: r.get("link"),
        created_at: r.get("created_at"),
        created_by: r.get("created_by"),
        updated_at: r.get("updated_at"),
        checked_at: r.get("checked_at"),
        group_id: r.get("group_id"),
        nacha_batch_id: r.get("nacha_batch_id"),
    }
}

pub struct NewPayment<'a> {
    pub id: Uuid,
    pub bill_id: Uuid,
    pub connection_id: Uuid,
    pub payee_id: Uuid,
    pub amount_cents: Cents,
    pub method: &'a str,
    pub idempotency_key: &'a str,
    pub created_at: DateTime<Utc>,
    pub created_by: &'a str,
}

/// Starts as `submitting`; the caller records what the bank said.
pub async fn insert_payment(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewPayment<'_>,
) -> anyhow::Result<PaymentRow> {
    let row = sqlx::query(concat!(
        "INSERT INTO payments (id, org_id, bill_id, connection_id, payee_id, amount_cents, method,
                               idempotency_key, status, created_at, created_by, updated_at, checked_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'submitting', $9, $10, $9, $9) RETURNING ",
        payment_cols!()
    ))
    .bind(new.id)
    .bind(org_id)
    .bind(new.bill_id)
    .bind(new.connection_id)
    .bind(new.payee_id)
    .bind(new.amount_cents)
    .bind(new.method)
    .bind(new.idempotency_key)
    .bind(new.created_at)
    .bind(new.created_by)
    .fetch_one(&mut **tx)
    .await?;
    Ok(payment(&row))
}

/// Puts a just-inserted payment into a group.
pub async fn assign_payment_group(
    tx: &mut Tx,
    payment_id: Uuid,
    group_id: Uuid,
) -> anyhow::Result<PaymentRow> {
    let row = sqlx::query(concat!(
        "UPDATE payments SET group_id = $2 WHERE id = $1 RETURNING ",
        payment_cols!()
    ))
    .bind(payment_id)
    .bind(group_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(payment(&row))
}

/// Inserts a NACHA batch payment in `'exported'` status linked to `batch_id`.
pub async fn insert_nacha_payment(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewPayment<'_>,
    batch_id: Uuid,
) -> anyhow::Result<PaymentRow> {
    let row = sqlx::query(concat!(
        "INSERT INTO payments (id, org_id, bill_id, connection_id, payee_id, amount_cents, method,
                               idempotency_key, status, created_at, created_by, updated_at, checked_at, nacha_batch_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'exported', $9, $10, $9, $9, $11) RETURNING ",
        payment_cols!()
    ))
    .bind(new.id)
    .bind(org_id)
    .bind(new.bill_id)
    .bind(new.connection_id)
    .bind(new.payee_id)
    .bind(new.amount_cents)
    .bind(new.method)
    .bind(new.idempotency_key)
    .bind(new.created_at)
    .bind(new.created_by)
    .bind(batch_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(payment(&row))
}

/// Payments belonging to a NACHA batch, in creation order.
pub async fn nacha_batch_payments(tx: &mut Tx, batch_id: Uuid) -> anyhow::Result<Vec<PaymentRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        payment_cols!(),
        " FROM payments WHERE nacha_batch_id = $1 ORDER BY seq ASC"
    ))
    .bind(batch_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(payment).collect())
}

/// Locks all payment rows belonging to a NACHA batch in deterministic order.
pub async fn nacha_batch_payments_for_update(
    tx: &mut Tx,
    batch_id: Uuid,
) -> anyhow::Result<Vec<PaymentRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        payment_cols!(),
        " FROM payments WHERE nacha_batch_id = $1 ORDER BY id ASC FOR UPDATE"
    ))
    .bind(batch_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(payment).collect())
}

/// Locks the payment for the rest of the transaction.
pub async fn get_payment(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PaymentRow>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        payment_cols!(),
        " FROM payments WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(payment))
}

pub struct PaymentUpdate<'a> {
    pub status: &'a str,
    pub request_id: Option<&'a str>,
    pub transaction_id: Option<&'a str>,
    pub failure: Option<&'a str>,
    pub link: Option<&'a str>,
}

/// Records what the bank said. Ids and links, once known, are kept.
pub async fn update_payment(
    tx: &mut Tx,
    id: Uuid,
    u: &PaymentUpdate<'_>,
    at: DateTime<Utc>,
) -> anyhow::Result<PaymentRow> {
    let row = sqlx::query(concat!(
        "UPDATE payments SET
             updated_at = CASE WHEN status IS DISTINCT FROM $2 THEN $7 ELSE updated_at END,
             status = $2,
             request_id = coalesce($3, request_id),
             transaction_id = coalesce($4, transaction_id),
             failure = $5,
             link = coalesce($6, link),
             checked_at = $7
         WHERE id = $1 RETURNING ",
        payment_cols!()
    ))
    .bind(id)
    .bind(u.status)
    .bind(u.request_id)
    .bind(u.transaction_id)
    .bind(u.failure)
    .bind(u.link)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(payment(&row))
}

pub async fn touch_payment(tx: &mut Tx, id: Uuid, at: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query("UPDATE payments SET checked_at = $2 WHERE id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

// ── Payment groups: several bills paid as one bank payment ──────────────────

/// One instruction to the bank standing behind several bills' payment
/// rows. Members mirror its status; their amounts sum to its total.
#[derive(Debug, Clone, Serialize)]
pub struct PaymentGroup {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub payee_id: Uuid,
    pub vendor_id: Uuid,
    pub amount_cents: Cents,
    pub method: String,
    pub idempotency_key: String,
    pub request_id: Option<String>,
    pub transaction_id: Option<String>,
    pub link: Option<String>,
    pub status: String,
    pub failure: Option<String>,
    pub remittance_suppressed_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    pub updated_at: DateTime<Utc>,
    pub checked_at: DateTime<Utc>,
}

macro_rules! payment_group_cols {
    () => {
        "id, connection_id, payee_id, vendor_id, amount_cents, method, idempotency_key, request_id, transaction_id, link, status, failure, remittance_suppressed_by, created_at, created_by, updated_at, checked_at"
    };
}

fn payment_group(r: &PgRow) -> PaymentGroup {
    PaymentGroup {
        id: r.get("id"),
        connection_id: r.get("connection_id"),
        payee_id: r.get("payee_id"),
        vendor_id: r.get("vendor_id"),
        amount_cents: r.get("amount_cents"),
        method: r.get("method"),
        idempotency_key: r.get("idempotency_key"),
        request_id: r.get("request_id"),
        transaction_id: r.get("transaction_id"),
        link: r.get("link"),
        status: r.get("status"),
        failure: r.get("failure"),
        remittance_suppressed_by: r.get("remittance_suppressed_by"),
        created_at: r.get("created_at"),
        created_by: r.get("created_by"),
        updated_at: r.get("updated_at"),
        checked_at: r.get("checked_at"),
    }
}

pub struct NewPaymentGroup<'a> {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub payee_id: Uuid,
    pub vendor_id: Uuid,
    pub amount_cents: Cents,
    pub method: &'a str,
    pub idempotency_key: &'a str,
    pub remittance_suppressed_by: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub created_by: &'a str,
}

/// Starts as `submitting`, like a member row.
pub async fn insert_payment_group(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewPaymentGroup<'_>,
) -> anyhow::Result<PaymentGroup> {
    let row = sqlx::query(concat!(
        "INSERT INTO payment_groups (id, org_id, connection_id, payee_id, vendor_id, amount_cents, method,
                               idempotency_key, status, remittance_suppressed_by, created_at, created_by, updated_at, checked_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'submitting', $9, $10, $11, $10, $10) RETURNING ",
        payment_group_cols!()
    ))
    .bind(new.id)
    .bind(org_id)
    .bind(new.connection_id)
    .bind(new.payee_id)
    .bind(new.vendor_id)
    .bind(new.amount_cents)
    .bind(new.method)
    .bind(new.idempotency_key)
    .bind(new.remittance_suppressed_by)
    .bind(new.created_at)
    .bind(new.created_by)
    .fetch_one(&mut **tx)
    .await?;
    Ok(payment_group(&row))
}

/// Locks the group for the rest of the transaction.
pub async fn get_payment_group(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PaymentGroup>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        payment_group_cols!(),
        " FROM payment_groups WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(payment_group))
}

/// The group a payment belongs to, without locking anything. Callers
/// that will change a grouped payment read this first and then lock the
/// group before any member row, so two of them working from different
/// members of one group queue up instead of deadlocking.
pub async fn payment_group_id(tx: &mut Tx, payment_id: Uuid) -> anyhow::Result<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT group_id FROM payments WHERE id = $1")
            .bind(payment_id)
            .fetch_optional(&mut **tx)
            .await?
            .flatten(),
    )
}

/// A group as it stands, for reads: takes no lock, so a read never
/// waits behind a bank call in flight.
pub async fn read_payment_group(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PaymentGroup>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        payment_group_cols!(),
        " FROM payment_groups WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(payment_group))
}

/// A group's member rows, oldest bill first (by bill id, the stable
/// order the group was created in).
pub async fn payment_group_members(tx: &mut Tx, group_id: Uuid) -> anyhow::Result<Vec<PaymentRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        payment_cols!(),
        " FROM payments WHERE group_id = $1 ORDER BY bill_id, seq"
    ))
    .bind(group_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(payment).collect())
}

/// Records what the bank said on the group and every member together:
/// a member's status never differs from its group's.
pub async fn update_payment_group(
    tx: &mut Tx,
    id: Uuid,
    u: &PaymentUpdate<'_>,
    at: DateTime<Utc>,
) -> anyhow::Result<PaymentGroup> {
    let row = sqlx::query(concat!(
        "UPDATE payment_groups SET
             updated_at = CASE WHEN status IS DISTINCT FROM $2 THEN $7 ELSE updated_at END,
             status = $2,
             request_id = coalesce($3, request_id),
             transaction_id = coalesce($4, transaction_id),
             failure = $5,
             link = coalesce($6, link),
             checked_at = $7
         WHERE id = $1 RETURNING ",
        payment_group_cols!()
    ))
    .bind(id)
    .bind(u.status)
    .bind(u.request_id)
    .bind(u.transaction_id)
    .bind(u.failure)
    .bind(u.link)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE payments SET \
             updated_at = CASE WHEN status IS DISTINCT FROM $2 THEN $7 ELSE updated_at END, \
             status = $2, \
             request_id = coalesce($3, request_id), \
             transaction_id = coalesce($4, transaction_id), \
             failure = $5, \
             link = coalesce($6, link), \
             checked_at = $7 \
         WHERE group_id = $1",
    )
    .bind(id)
    .bind(u.status)
    .bind(u.request_id)
    .bind(u.transaction_id)
    .bind(u.failure)
    .bind(u.link)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(payment_group(&row))
}

pub async fn touch_payment_group(tx: &mut Tx, id: Uuid, at: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query("UPDATE payment_groups SET checked_at = $2 WHERE id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE payments SET checked_at = $2 WHERE group_id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Bills whose live payment is one share of a group.
pub async fn grouped_bill_ids(tx: &mut Tx, bill_ids: &[Uuid]) -> anyhow::Result<Vec<Uuid>> {
    let ids = sqlx::query_scalar(
        "SELECT DISTINCT bill_id FROM payments WHERE bill_id = ANY($1) AND group_id IS NOT NULL \
         AND status IN ('submitting', 'awaiting_bank_approval', 'pending', 'sent')",
    )
    .bind(bill_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(ids)
}

/// Newest first.
pub async fn bill_payments(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Vec<PaymentRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        payment_cols!(),
        " FROM payments WHERE bill_id = $1 ORDER BY seq DESC"
    ))
    .bind(bill_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(payment).collect())
}

/// Newest first; `open_only` keeps those still going.
pub async fn list_payments(
    tx: &mut Tx,
    open_only: bool,
    limit: i64,
) -> anyhow::Result<Vec<PaymentRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        payment_cols!(),
        " FROM payments WHERE NOT $1 OR status IN ('submitting', 'awaiting_bank_approval', 'pending', 'exported')
          ORDER BY seq DESC LIMIT $2"
    ))
    .bind(open_only)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(payment).collect())
}

/// One line of what a vendor has been paid: a payment sent through the
/// bank, a charge on a card on file, or a bill recorded as paid another way.
#[derive(Debug, Clone, Serialize)]
pub struct VendorPayment {
    /// `bank`, `card` or `outside`.
    pub kind: String,
    /// The payment's, the charge's or (for `outside`) the bill's id.
    pub id: Uuid,
    pub at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub method: Option<String>,
    /// The payment's or charge's own status; `dismissed` for a charge a
    /// person set aside; `recorded` for `outside`.
    pub status: String,
    pub bill_id: Option<Uuid>,
    pub invoice_number: Option<String>,
    pub card_last_four: Option<String>,
    pub link: Option<String>,
}

/// Newest first. A bill paid by a sent bank payment or a posted card charge
/// shows as that payment or charge, never a second time as `outside`.
pub async fn vendor_payments(
    tx: &mut Tx,
    vendor_id: Uuid,
    limit: i64,
) -> anyhow::Result<Vec<VendorPayment>> {
    let rows = sqlx::query(
        "SELECT kind, id, at, amount_cents, method, status, bill_id, invoice_number, card_last_four, link FROM (
           SELECT 'bank' AS kind, p.id, p.created_at AS at, p.amount_cents, p.method, p.status,
                  p.bill_id, b.invoice_number, NULL::text AS card_last_four, p.link
             FROM payments p JOIN bills b ON b.id = p.bill_id
            WHERE b.vendor_id = $1
           UNION ALL
           SELECT 'card', c.id, c.charged_at, c.amount_cents, 'card',
                  CASE WHEN c.dismissed_at IS NOT NULL THEN 'dismissed' ELSE c.status END,
                  cb.bill_id, cb.invoice_number, vc.last_four, c.link
             FROM card_charges c
             JOIN vendor_cards vc ON vc.id = c.vendor_card_id
             LEFT JOIN LATERAL (
                 SELECT CASE WHEN count(l.bill_id) = 1 THEN min(l.bill_id::text)::uuid ELSE NULL END AS bill_id,
                        string_agg(b.invoice_number, ', ' ORDER BY b.invoice_number, b.id) AS invoice_number
                   FROM card_charge_bills l
                   JOIN bills b ON b.id = l.bill_id
                  WHERE l.charge_id = c.id
             ) cb ON true
            WHERE c.vendor_id = $1 AND NOT c.history_only
           UNION ALL
           SELECT 'outside', b.id, b.paid_on::timestamp AT TIME ZONE 'UTC', b.amount_cents, b.paid_method,
                  'recorded', b.id, b.invoice_number, NULL::text, NULL::text
             FROM bills b
            WHERE b.vendor_id = $1 AND b.state = 'paid' AND b.paid_on IS NOT NULL
              AND NOT EXISTS (SELECT 1 FROM payments p WHERE p.bill_id = b.id AND p.status = 'sent')
              AND NOT EXISTS (SELECT 1 FROM card_charge_bills l JOIN card_charges c ON c.id = l.charge_id WHERE l.bill_id = b.id AND c.status = 'posted')
         ) t ORDER BY at DESC, id LIMIT $2",
    )
    .bind(vendor_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    let mut payments: Vec<_> = rows
        .iter()
        .map(|r| VendorPayment {
            kind: r.get("kind"),
            id: r.get("id"),
            at: r.get("at"),
            amount_cents: r.get("amount_cents"),
            method: r.get("method"),
            status: r.get("status"),
            bill_id: r.get("bill_id"),
            invoice_number: r.get("invoice_number"),
            card_last_four: r.get("card_last_four"),
            link: r.get("link"),
        })
        .collect();
    let outside: Vec<_> = payments
        .iter()
        .filter(|p| p.kind == "outside")
        .map(|p| p.id)
        .collect();
    if !outside.is_empty() {
        let adjusted: std::collections::HashMap<_, _> =
            payables::adjusted_bills(tx, Some(&outside))
                .await?
                .into_iter()
                .collect();
        for payment in payments.iter_mut().filter(|p| p.kind == "outside") {
            if let Some(amount) = adjusted.get(&payment.id) {
                payment.amount_cents = amount.payable_cents;
            }
        }
    }
    Ok(payments)
}

/// Payments to ask the bank about: those still going, and sent ones young
/// enough to come back as an ACH return.
pub async fn payments_to_check(
    tx: &mut Tx,
    now: DateTime<Utc>,
    every: chrono::Duration,
    watch_sent_for: chrono::Duration,
    limit: i64,
) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        // One row per bank payment: a group's members share one answer,
        // so the bank is asked once for the group, not once per bill.
        // NACHA batch payments have no bank API and are never polled — neither
        // while exported nor during the 14-day returned-ACH watch after sent.
        "SELECT id FROM (
             SELECT DISTINCT ON (coalesce(group_id, id)) id, checked_at FROM payments
             WHERE nacha_batch_id IS NULL
               AND checked_at < $1 - $2
               AND (status IN ('submitting', 'awaiting_bank_approval', 'pending')
                    OR (status = 'sent' AND updated_at > $1 - $3))
             ORDER BY coalesce(group_id, id), checked_at, id
         ) p ORDER BY checked_at LIMIT $4",
    )
    .bind(now)
    .bind(every)
    .bind(watch_sent_for)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(|r| r.get("id")).collect())
}

/// Takes back a release whose payment didn't go, so the bill waits for a
/// person again.
pub async fn unrelease_bill(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("UPDATE bills SET released_at = NULL, released_by = NULL, release_by_person = true WHERE id = $1")
        .bind(bill_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A paid bill whose payment came back is open again, waiting for release.
pub async fn reopen_returned_bill(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE bills SET state = 'open', paid_on = NULL, paid_method = NULL, paid_reference = NULL,
                          released_at = NULL, released_by = NULL, release_by_person = true
         WHERE id = $1",
    )
    .bind(bill_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// ── People and sign-in ──────────────────────────────────────────────────────
//
// No row-level security on these tables (see 0006_people.sql), so every query
// names the organization or starts from a token that does.

#[derive(Debug, Clone, Serialize)]
pub struct Person {
    pub id: Uuid,
    pub org_id: Uuid,
    pub actor: String,
    pub email: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
}

macro_rules! person_cols {
    () => {
        "p.id, p.org_id, p.actor, p.email, p.name, p.created_at, p.created_by"
    };
}

fn person_from(r: &PgRow) -> Person {
    Person {
        id: r.get("id"),
        org_id: r.get("org_id"),
        actor: r.get("actor"),
        email: r.get("email"),
        name: r.get("name"),
        created_at: r.get("created_at"),
        created_by: r.get("created_by"),
    }
}

/// The person, organization name, and how this session was authenticated.
#[derive(Debug, Clone, Serialize)]
pub struct SignedIn {
    pub person: Person,
    pub org_name: String,
    pub auth_method: String,
    pub sso_connection_id: Option<Uuid>,
    pub suite_sub: Option<String>,
    pub suite_sid: Option<String>,
}

pub struct NewPerson<'a> {
    pub org_id: Uuid,
    pub actor: &'a str,
    pub email: &'a str,
    pub name: &'a str,
    pub created_at: DateTime<Utc>,
    pub created_by: &'a str,
}

/// Adds a person. None when the actor or email is already taken.
pub async fn insert_person(tx: &mut Tx, p: &NewPerson<'_>) -> anyhow::Result<Option<Person>> {
    let id = Uuid::new_v4();
    let r = sqlx::query(
        "INSERT INTO people (id, org_id, actor, email, name, created_at, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(p.org_id)
    .bind(p.actor)
    .bind(p.email)
    .bind(p.name)
    .bind(p.created_at)
    .bind(p.created_by)
    .execute(&mut **tx)
    .await?;
    if r.rows_affected() == 0 {
        return Ok(None);
    }
    set_actor_roles(tx, p.org_id, p.actor, &[Role::ApClerk]).await?;
    Ok(Some(Person {
        id,
        org_id: p.org_id,
        actor: p.actor.to_owned(),
        email: p.email.to_owned(),
        name: p.name.to_owned(),
        created_at: p.created_at,
        created_by: p.created_by.to_owned(),
    }))
}

/// Everyone in an organization who can sign in.
pub async fn people(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<Vec<Person>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        person_cols!(),
        " FROM people p WHERE p.org_id = $1 AND p.removed_at IS NULL ORDER BY p.name, p.actor"
    ))
    .bind(org_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(person_from).collect())
}

/// What Settings > People shows beside a person: when they were last invited
/// and when they last signed in. Sign-in is read from `sessions`, which keeps
/// ended ones, so it is never stored on the person.
#[derive(Debug, Clone, Serialize)]
pub struct PersonAccess {
    pub person_id: Uuid,
    pub invited_at: Option<DateTime<Utc>>,
    pub invited_by: Option<String>,
    pub last_signed_in_at: Option<DateTime<Utc>>,
}

pub async fn people_access(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<Vec<PersonAccess>> {
    let rows = sqlx::query(
        "SELECT p.id, p.invited_at, p.invited_by,
                (SELECT max(s.created_at) FROM sessions s WHERE s.person_id = p.id) AS last_signed_in_at
         FROM people p WHERE p.org_id = $1 AND p.removed_at IS NULL",
    )
    .bind(org_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| PersonAccess {
            person_id: r.get("id"),
            invited_at: r.get("invited_at"),
            invited_by: r.get("invited_by"),
            last_signed_in_at: r.get("last_signed_in_at"),
        })
        .collect())
}

/// Locks a person for an invitation and returns them with when they were
/// last invited. None if nobody here signs in as `actor`.
pub async fn person_for_invitation(
    tx: &mut Tx,
    org_id: Uuid,
    actor: &str,
) -> anyhow::Result<Option<(Person, Option<DateTime<Utc>>)>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        person_cols!(),
        ", p.invited_at FROM people p
         WHERE p.org_id = $1 AND p.actor = $2 AND p.removed_at IS NULL FOR UPDATE"
    ))
    .bind(org_id)
    .bind(actor)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(|r| (person_from(r), r.get("invited_at"))))
}

pub async fn mark_person_invited(
    tx: &mut Tx,
    org_id: Uuid,
    person_id: Uuid,
    at: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE people SET invited_at = $3, invited_by = $4 WHERE org_id = $1 AND id = $2")
        .bind(org_id)
        .bind(person_id)
        .bind(at)
        .bind(by)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Revokes a person's person API keys, browser sessions, and back-channel
/// logout session routes in one company inside an active transaction.
pub async fn revoke_person_credentials(
    tx: &mut Tx,
    org_id: Uuid,
    person_id: Uuid,
    actor: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE api_keys SET revoked_at = $3
          WHERE org_id = $1 AND actor = $2 AND kind = 'person' AND revoked_at IS NULL",
    )
    .bind(org_id)
    .bind(actor)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "DELETE FROM suite_session_routes
          WHERE session_token_hash IN (
              SELECT token_hash FROM sessions WHERE person_id = $1 AND ended_at IS NULL
          )",
    )
    .bind(person_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE sessions SET ended_at = $2 WHERE person_id = $1 AND ended_at IS NULL")
        .bind(person_id)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Removes a person and ends their sessions and person API keys. None if there
/// was no such person.
pub async fn remove_person(
    tx: &mut Tx,
    org_id: Uuid,
    actor: &str,
    at: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<Option<Uuid>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE people SET removed_at = $3, removed_by = $4
         WHERE org_id = $1 AND actor = $2 AND removed_at IS NULL RETURNING id",
    )
    .bind(org_id)
    .bind(actor)
    .bind(at)
    .bind(by)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(id) = id {
        sqlx::query("DELETE FROM actor_roles WHERE org_id = $1 AND actor = $2")
            .bind(org_id)
            .bind(actor)
            .execute(&mut **tx)
            .await?;
        sqlx::query("DELETE FROM suite_subjects WHERE org_id = $1 AND person_id = $2")
            .bind(org_id)
            .bind(id)
            .execute(&mut **tx)
            .await?;
        sqlx::query("DELETE FROM directory_suspensions WHERE org_id = $1 AND person_id = $2")
            .bind(org_id)
            .bind(id)
            .execute(&mut **tx)
            .await?;
        sqlx::query("DELETE FROM directory_notices WHERE org_id = $1 AND person_id = $2")
            .bind(org_id)
            .bind(id)
            .execute(&mut **tx)
            .await?;
        revoke_person_credentials(tx, org_id, id, actor, at).await?;
    }
    Ok(id)
}

/// Actors of everyone who can sign in, locked until the transaction ends so
/// two removals at once can't leave nobody.
pub async fn lock_people(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT actor FROM people WHERE org_id = $1 AND removed_at IS NULL ORDER BY actor FOR UPDATE",
    )
    .bind(org_id)
    .fetch_all(&mut **tx)
    .await?)
}

#[derive(Debug, Clone, Serialize)]
pub struct Organization {
    pub time_zone: payvy_domain::calendar::Tz,
    pub id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
}

fn organization_from(r: &PgRow) -> anyhow::Result<Organization> {
    Ok(Organization {
        time_zone: r.get::<&str, _>("time_zone").parse()?,
        id: r.get("id"),
        name: r.get("name"),
        created_at: r.get("created_at"),
    })
}

/// The organization itself. Like people, it has no row-level security (it is
/// what the policy names), so the query names it.
pub async fn organization(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<Option<Organization>> {
    let row =
        sqlx::query("SELECT id, name, time_zone, created_at FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_optional(&mut **tx)
            .await?;
    row.as_ref().map(organization_from).transpose()
}

/// The organization, its row locked until the transaction ends.
pub async fn lock_organization(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<Option<Organization>> {
    let row = sqlx::query(
        "SELECT id, name, time_zone, created_at FROM organizations WHERE id = $1 FOR UPDATE",
    )
    .bind(org_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(organization_from).transpose()
}

pub async fn set_organization_time_zone(
    tx: &mut Tx,
    org_id: Uuid,
    zone: &str,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE organizations SET time_zone = $2 WHERE id = $1")
        .bind(org_id)
        .bind(zone)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn rename_organization(
    tx: &mut Tx,
    org_id: Uuid,
    name: &str,
) -> anyhow::Result<Organization> {
    let row = sqlx::query(
        "UPDATE organizations SET name = $2 WHERE id = $1 RETURNING id, name, time_zone, created_at",
    )
    .bind(org_id)
    .bind(name)
    .fetch_one(&mut **tx)
    .await?;
    organization_from(&row)
}

impl Store {
    /// Every organization this email can sign in to.
    pub async fn people_by_email(&self, email: &str) -> anyhow::Result<Vec<SignedIn>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            person_cols!(),
            ", o.name AS org_name FROM people p
             JOIN organizations o ON o.id = p.org_id
             WHERE p.email = $1 AND p.removed_at IS NULL ORDER BY o.name"
        ))
        .bind(email)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| SignedIn {
                person: person_from(r),
                org_name: r.get("org_name"),
                auth_method: "link".to_owned(),
                sso_connection_id: None,
                suite_sub: None,
                suite_sid: None,
            })
            .collect())
    }

    /// Sign-in links made for this person since a time, used or not.
    pub async fn recent_sign_in_links(
        &self,
        person_id: Uuid,
        since: DateTime<Utc>,
    ) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM sign_in_links WHERE person_id = $1 AND created_at >= $2",
        )
        .bind(person_id)
        .bind(since)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn insert_sign_in_link(
        &self,
        token_hash: &str,
        person_id: Uuid,
        at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO sign_in_links (token_hash, person_id, created_at, expires_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(token_hash)
        .bind(person_id)
        .bind(at)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Uses a sign-in link and starts a session, in one transaction. None if
    /// the link is unknown, used, expired, or its person was removed or suspended.
    pub async fn redeem_sign_in_link(
        &self,
        link_hash: &str,
        session_hash: &str,
        at: DateTime<Utc>,
        session_expires_at: DateTime<Utc>,
    ) -> anyhow::Result<Option<SignedIn>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "UPDATE sign_in_links l SET used_at = $2
             FROM people p
             WHERE l.token_hash = $1 AND l.used_at IS NULL AND l.expires_at > $2
               AND p.id = l.person_id AND p.removed_at IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM sso_org_routes r
                    WHERE r.org_id = p.org_id AND r.required = true
               )
               AND NOT EXISTS (
                   SELECT 1 FROM suite_org_routes sr
                    WHERE sr.org_id = p.org_id AND sr.enforced = true
               )
             RETURNING l.person_id, p.org_id",
        )
        .bind(link_hash)
        .bind(at)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let person_id: Uuid = row.get("person_id");
        let org_id: Uuid = row.get("org_id");
        if person_is_suspended(&mut tx, org_id, person_id).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        sqlx::query(
            "INSERT INTO sessions (token_hash, person_id, created_at, expires_at) VALUES ($1, $2, $3, $4)",
        )
        .bind(session_hash)
        .bind(person_id)
        .bind(at)
        .bind(session_expires_at)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            person_cols!(),
            ", o.name AS org_name FROM people p
             JOIN organizations o ON o.id = p.org_id WHERE p.id = $1"
        ))
        .bind(person_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(SignedIn {
            person: person_from(&row),
            org_name: row.get("org_name"),
            auth_method: "link".to_owned(),
            sso_connection_id: None,
            suite_sub: None,
            suite_sid: None,
        }))
    }

    /// Who a session cookie belongs to; None if unknown, ended, expired,
    /// past its SSO connection's `session_hours`, or the person was removed or
    /// currently has a live directory suspension.
    pub async fn session(
        &self,
        session_hash: &str,
        at: DateTime<Utc>,
    ) -> anyhow::Result<Option<SignedIn>> {
        let row = sqlx::query(concat!(
            "SELECT ",
            person_cols!(),
            ", o.name AS org_name, s.auth_method, s.sso_connection_id, s.suite_sub, s.suite_sid
              FROM sessions s
              JOIN people p ON p.id = s.person_id
              JOIN organizations o ON o.id = p.org_id
              LEFT JOIN sso_org_routes r ON r.connection_id = s.sso_connection_id
              WHERE s.token_hash = $1 AND s.ended_at IS NULL AND s.expires_at > $2
                AND p.removed_at IS NULL
                AND (s.auth_method IN ('link', 'suite')
                     OR s.created_at + make_interval(hours => COALESCE(r.session_hours, 12)) > $2)"
        ))
        .bind(session_hash)
        .bind(at)
        .fetch_optional(&self.pool)
        .await?;
        let Some(r) = row else {
            return Ok(None);
        };
        let person = person_from(&r);
        if self
            .person_has_live_suspension(person.org_id, person.id)
            .await?
        {
            return Ok(None);
        }
        Ok(Some(SignedIn {
            person,
            org_name: r.get("org_name"),
            auth_method: r.get("auth_method"),
            sso_connection_id: r.get("sso_connection_id"),
            suite_sub: r.get("suite_sub"),
            suite_sid: r.get("suite_sid"),
        }))
    }

    pub async fn end_session(&self, session_hash: &str, at: DateTime<Utc>) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE sessions SET ended_at = $2 WHERE token_hash = $1 AND ended_at IS NULL")
            .bind(session_hash)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM suite_session_routes WHERE session_token_hash = $1")
            .bind(session_hash)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// A company an email address can sign in to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Company {
    pub id: Uuid,
    pub name: String,
}

/// What opening an emailed sign-in link led to.
#[derive(Debug, Clone)]
pub enum OpenedLink {
    /// One company (or the one the link was sent for): signed in.
    SignedIn(Box<SignedIn>),
    /// Several: the person picks one with the choice ticket.
    Choose(Vec<Company>),
    /// Unknown, used, expired, or the address belongs to no company now.
    Invalid,
}

/// Why choosing or switching to a company didn't start a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotSignedIn {
    /// The ticket or session is unknown, used, ended or expired.
    Expired,
    /// The address doesn't belong to that company (any more).
    NotMember,
    /// An SSO session vouches only for its own company and cannot switch.
    SsoSession,
    /// The target company requires single sign-on.
    SsoRequired,
    /// The target company uses shared sign-in (linked to an organisation directory).
    SuiteRequired,
}

/// Checks whether `(org_id, person_id)` has a live row in the forced-RLS
/// `directory_suspensions` table by setting transaction-local `payvy.org_id`.
async fn person_is_suspended(
    tx: &mut Transaction<'static, Postgres>,
    org_id: Uuid,
    person_id: Uuid,
) -> anyhow::Result<bool> {
    sqlx::query("SELECT set_config('payvy.org_id', $1, true)")
        .bind(org_id.to_string())
        .execute(&mut **tx)
        .await?;
    let suspended: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM directory_suspensions
              WHERE org_id = $1 AND person_id = $2
         )",
    )
    .bind(org_id)
    .bind(person_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(suspended)
}

/// Companies an email address can sign in to by emailed link right now
/// (excluding SSO-required, suite-enforced, and suspended memberships).
async fn eligible_email_link_companies(
    tx: &mut Transaction<'static, Postgres>,
    email: &str,
) -> anyhow::Result<Vec<Company>> {
    let rows = sqlx::query(
        "SELECT o.id, o.name, p.id AS person_id
           FROM people p
           JOIN organizations o ON o.id = p.org_id
          WHERE p.email = $1 AND p.removed_at IS NULL
            AND NOT EXISTS (
                SELECT 1 FROM sso_org_routes r
                 WHERE r.org_id = p.org_id AND r.required = true
            )
            AND NOT EXISTS (
                SELECT 1 FROM suite_org_routes sr
                 WHERE sr.org_id = p.org_id AND sr.enforced = true
            )
          ORDER BY o.name, o.id",
    )
    .bind(email)
    .fetch_all(&mut **tx)
    .await?;
    let mut companies = Vec::with_capacity(rows.len());
    for r in rows {
        let org_id: Uuid = r.get("id");
        let person_id: Uuid = r.get("person_id");
        if !person_is_suspended(tx, org_id, person_id).await? {
            companies.push(Company {
                id: org_id,
                name: r.get("name"),
            });
        }
    }
    Ok(companies)
}

/// The active, unsuspended person with this email in this company, locked
/// against removal/suspension until the transaction ends.
async fn member(
    tx: &mut Transaction<'static, Postgres>,
    email: &str,
    org_id: Uuid,
) -> anyhow::Result<Option<SignedIn>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        person_cols!(),
        ", o.name AS org_name FROM people p
         JOIN organizations o ON o.id = p.org_id
         WHERE p.email = $1 AND p.org_id = $2 AND p.removed_at IS NULL
         FOR SHARE OF p"
    ))
    .bind(email)
    .bind(org_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(r) = row else {
        return Ok(None);
    };
    let person = person_from(&r);
    if person_is_suspended(tx, person.org_id, person.id).await? {
        return Ok(None);
    }
    Ok(Some(SignedIn {
        person,
        org_name: r.get("org_name"),
        auth_method: "link".to_owned(),
        sso_connection_id: None,
        suite_sub: None,
        suite_sid: None,
    }))
}

/// Active people in `org_id` matching `email` (lowercase), inside an active tx.
/// Returns all matches so callers can explicitly refuse ambiguous matches.
pub async fn people_by_email_in_org(
    tx: &mut Tx,
    org_id: Uuid,
    email: &str,
) -> anyhow::Result<Vec<Person>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        person_cols!(),
        " FROM people p WHERE p.org_id = $1 AND p.email = $2 AND p.removed_at IS NULL FOR SHARE"
    ))
    .bind(org_id)
    .bind(email)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(person_from).collect())
}

/// Active person in `org_id` matching `email` (lowercase), inside an active tx.
pub async fn person_by_email_in_org(
    tx: &mut Tx,
    org_id: Uuid,
    email: &str,
) -> anyhow::Result<Option<Person>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        person_cols!(),
        " FROM people p WHERE p.org_id = $1 AND p.email = $2 AND p.removed_at IS NULL FOR SHARE"
    ))
    .bind(org_id)
    .bind(email)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(person_from))
}

/// Active person in `org_id` matching `actor`, inside an active tx.
pub async fn person_by_actor_in_org(
    tx: &mut Tx,
    org_id: Uuid,
    actor: &str,
) -> anyhow::Result<Option<Person>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        person_cols!(),
        " FROM people p WHERE p.org_id = $1 AND p.actor = $2 AND p.removed_at IS NULL"
    ))
    .bind(org_id)
    .bind(actor)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(person_from))
}

async fn org_requires_suite(
    tx: &mut Transaction<'static, Postgres>,
    org_id: Uuid,
) -> anyhow::Result<bool> {
    let enf: Option<bool> =
        sqlx::query_scalar("SELECT enforced FROM suite_org_routes WHERE org_id = $1")
            .bind(org_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(enf.unwrap_or(false))
}

async fn org_requires_sso(
    tx: &mut Transaction<'static, Postgres>,
    org_id: Uuid,
) -> anyhow::Result<bool> {
    let req: Option<bool> =
        sqlx::query_scalar("SELECT required FROM sso_org_routes WHERE org_id = $1")
            .bind(org_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(req.unwrap_or(false))
}

async fn insert_session(
    tx: &mut Transaction<'static, Postgres>,
    session_hash: &str,
    person_id: Uuid,
    at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO sessions (token_hash, person_id, created_at, expires_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(session_hash)
    .bind(person_id)
    .bind(at)
    .bind(expires_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Hashes and lifetimes for opening a link.
pub struct OpenLink<'a> {
    pub link_hash: &'a str,
    pub session_hash: &'a str,
    pub choice_hash: &'a str,
    pub at: DateTime<Utc>,
    pub session_expires_at: DateTime<Utc>,
    pub choice_expires_at: DateTime<Utc>,
}

impl Store {
    /// The companies an email address can sign in to by emailed link now
    /// (excluding companies that require SSO/shared sign-in or where the
    /// person currently has a live directory suspension), by name.
    pub async fn companies_for_email_link(&self, email: &str) -> anyhow::Result<Vec<Company>> {
        let mut tx = self.pool.begin().await?;
        let companies = eligible_email_link_companies(&mut tx, email).await?;
        tx.rollback().await?;
        Ok(companies)
    }

    /// The companies an email address belongs to now, by name.
    pub async fn companies_for_email(&self, email: &str) -> anyhow::Result<Vec<Company>> {
        let rows = sqlx::query(
            "SELECT o.id, o.name FROM people p JOIN organizations o ON o.id = p.org_id
             WHERE p.email = $1 AND p.removed_at IS NULL ORDER BY o.name, o.id",
        )
        .bind(email)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| Company {
                id: r.get("id"),
                name: r.get("name"),
            })
            .collect())
    }

    /// Sign-in links sent to this address since a time, used or not.
    pub async fn recent_email_links(
        &self,
        email: &str,
        since: DateTime<Utc>,
    ) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM email_proofs WHERE kind = 'link' AND email = $1 AND created_at >= $2",
        )
        .bind(email)
        .bind(since)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Records an emailed link (only its hash), optionally for one company.
    pub async fn insert_email_link(
        &self,
        token_hash: &str,
        email: &str,
        org_id: Option<Uuid>,
        at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO email_proofs (token_hash, kind, email, org_id, created_at, expires_at)
             VALUES ($1, 'link', $2, $3, $4, $5)",
        )
        .bind(token_hash)
        .bind(email)
        .bind(org_id)
        .bind(at)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Uses an emailed link, once. Signs in when the address belongs to one
    /// company, or to the one the link was sent for; with several, records a
    /// choice ticket. All in one transaction.
    pub async fn open_email_link(&self, o: &OpenLink<'_>) -> anyhow::Result<OpenedLink> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "UPDATE email_proofs SET used_at = $2
             WHERE token_hash = $1 AND kind = 'link' AND used_at IS NULL AND expires_at > $2
             RETURNING email, org_id",
        )
        .bind(o.link_hash)
        .bind(o.at)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(OpenedLink::Invalid);
        };
        let email: String = row.get("email");
        let sent_for: Option<Uuid> = row.get("org_id");
        let mut target = match sent_for {
            Some(org)
                if !org_requires_sso(&mut tx, org).await?
                    && !org_requires_suite(&mut tx, org).await? =>
            {
                member(&mut tx, &email, org).await?
            }
            _ => None,
        };
        let mut choices: Vec<Company> = Vec::new();
        if target.is_none() {
            choices = eligible_email_link_companies(&mut tx, &email).await?;
            match choices.as_slice() {
                [] => {
                    // Used up all the same, so it can't be tried again later.
                    tx.commit().await?;
                    return Ok(OpenedLink::Invalid);
                }
                [only] => {
                    target = member(&mut tx, &email, only.id).await?;
                    if target.is_none() {
                        tx.commit().await?;
                        return Ok(OpenedLink::Invalid);
                    }
                }
                _ => {}
            }
        }
        if let Some(signed_in) = target {
            insert_session(
                &mut tx,
                o.session_hash,
                signed_in.person.id,
                o.at,
                o.session_expires_at,
            )
            .await?;
            tx.commit().await?;
            return Ok(OpenedLink::SignedIn(Box::new(signed_in)));
        }
        sqlx::query(
            "INSERT INTO email_proofs (token_hash, kind, email, created_at, expires_at)
             VALUES ($1, 'choice', $2, $3, $4)",
        )
        .bind(o.choice_hash)
        .bind(&email)
        .bind(o.at)
        .bind(o.choice_expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(OpenedLink::Choose(choices))
    }

    /// Picks a company with a choice ticket. Membership and SSO requirement are
    /// checked now; a company the address no longer belongs to (or that
    /// requires SSO) is refused and the ticket stays usable for another.
    pub async fn choose_company(
        &self,
        choice_hash: &str,
        org_id: Uuid,
        session_hash: &str,
        at: DateTime<Utc>,
        session_expires_at: DateTime<Utc>,
    ) -> anyhow::Result<Result<SignedIn, NotSignedIn>> {
        let mut tx = self.pool.begin().await?;
        let email: Option<String> = sqlx::query_scalar(
            "SELECT email FROM email_proofs
             WHERE token_hash = $1 AND kind = 'choice' AND used_at IS NULL AND expires_at > $2
             FOR UPDATE",
        )
        .bind(choice_hash)
        .bind(at)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(email) = email else {
            return Ok(Err(NotSignedIn::Expired));
        };
        if org_requires_sso(&mut tx, org_id).await? {
            return Ok(Err(NotSignedIn::SsoRequired));
        }
        if org_requires_suite(&mut tx, org_id).await? {
            return Ok(Err(NotSignedIn::SuiteRequired));
        }
        let Some(signed_in) = member(&mut tx, &email, org_id).await? else {
            return Ok(Err(NotSignedIn::NotMember));
        };
        sqlx::query("UPDATE email_proofs SET used_at = $2 WHERE token_hash = $1")
            .bind(choice_hash)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        insert_session(
            &mut tx,
            session_hash,
            signed_in.person.id,
            at,
            session_expires_at,
        )
        .await?;
        tx.commit().await?;
        Ok(Ok(signed_in))
    }

    /// Moves a signed-in browser to another company its address belongs to:
    /// ends this session and starts one there, checking membership now.
    /// Refused if the current session came from SSO (a provider vouches only
    /// for its own company) or if the target company requires SSO.
    pub async fn switch_company(
        &self,
        session_hash: &str,
        org_id: Uuid,
        new_session_hash: &str,
        at: DateTime<Utc>,
        session_expires_at: DateTime<Utc>,
    ) -> anyhow::Result<Result<SignedIn, NotSignedIn>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT p.id AS person_id, p.org_id AS current_org_id, p.email, s.auth_method
               FROM sessions s JOIN people p ON p.id = s.person_id
              WHERE s.token_hash = $1 AND s.ended_at IS NULL AND s.expires_at > $2
                AND p.removed_at IS NULL
              FOR UPDATE OF s",
        )
        .bind(session_hash)
        .bind(at)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(Err(NotSignedIn::Expired));
        };
        let current_person_id: Uuid = row.get("person_id");
        let current_org_id: Uuid = row.get("current_org_id");
        if person_is_suspended(&mut tx, current_org_id, current_person_id).await? {
            return Ok(Err(NotSignedIn::Expired));
        }
        let auth_method: String = row.get("auth_method");
        if auth_method != "link" {
            return Ok(Err(NotSignedIn::SsoSession));
        }
        if org_requires_sso(&mut tx, org_id).await? {
            return Ok(Err(NotSignedIn::SsoRequired));
        }
        if org_requires_suite(&mut tx, org_id).await? {
            return Ok(Err(NotSignedIn::SuiteRequired));
        }
        let email: String = row.get("email");
        let Some(signed_in) = member(&mut tx, &email, org_id).await? else {
            return Ok(Err(NotSignedIn::NotMember));
        };
        sqlx::query("UPDATE sessions SET ended_at = $2 WHERE token_hash = $1")
            .bind(session_hash)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        insert_session(
            &mut tx,
            new_session_hash,
            signed_in.person.id,
            at,
            session_expires_at,
        )
        .await?;
        tx.commit().await?;
        Ok(Ok(signed_in))
    }
}

/// Payee proposals waiting for a person, oldest first.
pub async fn open_payee_proposals(tx: &mut Tx) -> anyhow::Result<Vec<Payee>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        payee_cols!(),
        " FROM vendor_payees WHERE status = 'proposed' ORDER BY created_at"
    ))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(payee).collect())
}

/// Workflow proposals waiting for a person, for any vendor or the default,
/// oldest first.
pub async fn open_workflow_proposals(tx: &mut Tx) -> anyhow::Result<Vec<WorkflowRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        workflow_cols!(),
        " FROM workflows WHERE status = 'proposed' ORDER BY created_at"
    ))
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(workflow_row).collect()
}

// Recipient invitations contain no bank details or onboarding links.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct PayeeInvite {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub connection_id: Uuid,
    pub contact_email: String,
    pub method: String,
    pub status: String,
    pub mercury_invite_id: Option<String>,
    pub proposal_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
}

pub async fn vendor_payee_invites(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<PayeeInvite>> {
    Ok(sqlx::query_as::<_, PayeeInvite>(
        "SELECT * FROM vendor_payee_invites WHERE vendor_id = $1 ORDER BY created_at DESC, id",
    )
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?)
}

pub async fn get_payee_invite(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PayeeInvite>> {
    Ok(sqlx::query_as::<_, PayeeInvite>(
        "SELECT * FROM vendor_payee_invites WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?)
}

pub async fn insert_payee_invite(
    tx: &mut Tx,
    org_id: Uuid,
    invite: &PayeeInvite,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO vendor_payee_invites (id, org_id, vendor_id, connection_id, contact_email, method, status, created_at, created_by)
        VALUES ($1, $2, $3, $4, $5, $6, 'unknown', $7, $8)")
        .bind(invite.id).bind(org_id).bind(invite.vendor_id).bind(invite.connection_id)
        .bind(&invite.contact_email).bind(&invite.method).bind(invite.created_at).bind(&invite.created_by)
        .execute(&mut **tx).await?;
    Ok(())
}

pub async fn update_payee_invite(tx: &mut Tx, invite: &PayeeInvite) -> anyhow::Result<()> {
    sqlx::query("UPDATE vendor_payee_invites SET status = $2, mercury_invite_id = $3, proposal_id = $4 WHERE id = $1")
        .bind(invite.id).bind(&invite.status).bind(&invite.mercury_invite_id).bind(invite.proposal_id)
        .execute(&mut **tx).await?;
    Ok(())
}

/// Open invitations Mercury can tell us about, least recently checked first:
/// waiting for the vendor, or completed without a proposal yet. Invitations
/// whose delivery is uncertain need a person, and ones on a replaced
/// connection can't be resolved, so neither is checked.
pub async fn invites_to_check(
    tx: &mut Tx,
    now: DateTime<Utc>,
    every: chrono::Duration,
    limit: i64,
) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT i.id FROM vendor_payee_invites i
         JOIN bank_connections c ON c.id = i.connection_id AND c.retired_at IS NULL
         WHERE i.mercury_invite_id IS NOT NULL AND i.proposal_id IS NULL
           AND i.status IN ('created', 'completed')
           AND (i.checked_at IS NULL OR i.checked_at < $1 - $2)
         ORDER BY i.checked_at NULLS FIRST, i.created_at LIMIT $3",
    )
    .bind(now)
    .bind(every)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(|r| r.get("id")).collect())
}

pub async fn mark_invite_checked(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query("UPDATE vendor_payee_invites SET checked_at = $2 WHERE id = $1")
        .bind(id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Serialize competing invitation commands before any external effect.
pub async fn lock_invite_vendor(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<bool> {
    Ok(
        sqlx::query("SELECT id FROM vendors WHERE id = $1 FOR UPDATE")
            .bind(vendor_id)
            .fetch_optional(&mut **tx)
            .await?
            .is_some(),
    )
}

pub mod airwallex;
pub mod bill_arrivals;
pub mod cards;
pub mod purchase_orders;
pub mod ramp;
pub mod supporting_documents;

/// Serialize connection changes and payee decisions, including the empty-bank case.
pub async fn lock_bank(tx: &mut Tx, org: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("bank:{org}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

// ── Auto-pay limits ─────────────────────────────────────────────────────────

/// The company's auto-pay limit (None: the default applies) and every
/// vendor's own.
#[derive(Debug, Clone, Default)]
pub struct AutoPayLimits {
    pub company: Option<Cents>,
    pub vendors: std::collections::HashMap<Uuid, Cents>,
}

impl AutoPayLimits {
    pub fn for_vendor(&self, vendor_id: Uuid) -> payvy_domain::workflow::AutoPayLimit {
        payvy_domain::workflow::AutoPayLimit::effective(
            self.company,
            self.vendors.get(&vendor_id).copied(),
        )
    }
}

/// Every limit in the organization. A small table: one row per vendor that
/// has its own limit, plus the company's.
pub async fn auto_pay_limits(tx: &mut Tx) -> anyhow::Result<AutoPayLimits> {
    let rows = sqlx::query("SELECT vendor_id, limit_cents FROM auto_pay_limits")
        .fetch_all(&mut **tx)
        .await?;
    let mut out = AutoPayLimits::default();
    for r in rows {
        match r.get::<Option<Uuid>, _>("vendor_id") {
            Some(v) => {
                out.vendors.insert(v, r.get("limit_cents"));
            }
            None => out.company = Some(r.get("limit_cents")),
        }
    }
    Ok(out)
}

/// The company's and this vendor's limits, for a payment about to be sent.
/// Holds the organization's limit lock (shared) until the transaction ends,
/// so a limit changed at the same moment waits for a payment being decided
/// under the old one instead of racing it, even where no row exists yet.
pub async fn auto_pay_limits_for_payment(
    tx: &mut Tx,
    org_id: Uuid,
    vendor_id: Uuid,
) -> anyhow::Result<(Option<Cents>, Option<Cents>)> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('payvy.auto_pay_limits.' || $1::text, 0))",
    )
    .bind(org_id)
    .execute(&mut **tx)
    .await?;
    let rows = sqlx::query(
        "SELECT vendor_id, limit_cents FROM auto_pay_limits
         WHERE vendor_id IS NULL OR vendor_id = $1",
    )
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    let (mut company, mut vendor) = (None, None);
    for r in rows {
        match r.get::<Option<Uuid>, _>("vendor_id") {
            Some(_) => vendor = Some(r.get("limit_cents")),
            None => company = Some(r.get("limit_cents")),
        }
    }
    Ok((company, vendor))
}

/// Sets the company's limit (vendor None) or a vendor's; `limit` None
/// removes a vendor's own limit so it follows the company's.
pub async fn set_auto_pay_limit(
    tx: &mut Tx,
    org_id: Uuid,
    vendor_id: Option<Uuid>,
    limit: Option<Cents>,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM auto_pay_limits WHERE vendor_id IS NOT DISTINCT FROM $1")
        .bind(vendor_id)
        .execute(&mut **tx)
        .await?;
    if let Some(cents) = limit {
        sqlx::query(
            "INSERT INTO auto_pay_limits (id, org_id, vendor_id, limit_cents, set_by, set_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(Uuid::new_v4())
        .bind(org_id)
        .bind(vendor_id)
        .bind(cents)
        .bind(actor)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Serializes changes to auto-pay limits within one organization, and with
/// automatic payments being sent (`auto_pay_limits_for_payment`).
pub async fn lock_auto_pay_limits(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('payvy.auto_pay_limits.' || $1::text, 0))",
    )
    .bind(org_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Called only inside the transaction that inserts this extraction.
pub async fn set_extraction_analysis(
    tx: &mut Tx,
    id: Uuid,
    analysis: &serde_json::Value,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE extractions SET analysis=$2 WHERE id=$1 AND analysis IS NULL")
        .bind(id)
        .bind(analysis)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

// ── Bill batches ────────────────────────────────────────────────────────────

/// "Create N bills" on a file of several invoices: one request, its parts.
#[derive(Debug, Clone, Serialize)]
pub struct BillBatch {
    pub id: Uuid,
    pub document_id: Uuid,
    pub request_id: Uuid,
    pub requested_by: String,
    pub requested_at: DateTime<Utc>,
}

/// One invoice of a batch: its document, and what became of it.
#[derive(Debug, Clone, Serialize)]
pub struct BillBatchPart {
    pub id: Uuid,
    pub batch_id: Uuid,
    pub position: i32,
    pub document_id: Uuid,
    pub pages: Vec<i32>,
    pub invoice_number: Option<String>,
    pub total_cents: Option<i64>,
    /// reading, created, stacked, needs_you or withdrawn
    pub state: String,
    pub bill_id: Option<Uuid>,
    pub note: Option<String>,
    pub attempts: i32,
    pub updated_at: DateTime<Utc>,
}

macro_rules! batch_cols {
    () => {
        "id, document_id, request_id, requested_by, requested_at"
    };
}
macro_rules! part_cols {
    () => {
        "id, batch_id, position, document_id, pages, invoice_number, total_cents, state, bill_id, note, attempts, updated_at"
    };
}

fn bill_batch(r: &sqlx::postgres::PgRow) -> BillBatch {
    BillBatch {
        id: r.get("id"),
        document_id: r.get("document_id"),
        request_id: r.get("request_id"),
        requested_by: r.get("requested_by"),
        requested_at: r.get("requested_at"),
    }
}

fn bill_batch_part(r: &sqlx::postgres::PgRow) -> BillBatchPart {
    BillBatchPart {
        id: r.get("id"),
        batch_id: r.get("batch_id"),
        position: r.get("position"),
        document_id: r.get("document_id"),
        pages: r.get("pages"),
        invoice_number: r.get("invoice_number"),
        total_cents: r.get("total_cents"),
        state: r.get("state"),
        bill_id: r.get("bill_id"),
        note: r.get("note"),
        attempts: r.get("attempts"),
        updated_at: r.get("updated_at"),
    }
}

/// The batch a request made, if it was made already (a retry or double click).
pub async fn bill_batch_by_request(
    tx: &mut Tx,
    request_id: Uuid,
) -> anyhow::Result<Option<BillBatch>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        batch_cols!(),
        " FROM bill_batches WHERE request_id = $1"
    ))
    .bind(request_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(bill_batch))
}

/// The newest batch made from a document, if any.
pub async fn latest_bill_batch(
    tx: &mut Tx,
    document_id: Uuid,
) -> anyhow::Result<Option<BillBatch>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        batch_cols!(),
        " FROM bill_batches WHERE document_id = $1 ORDER BY requested_at DESC, id LIMIT 1"
    ))
    .bind(document_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(bill_batch))
}

pub async fn insert_bill_batch(
    tx: &mut Tx,
    org_id: Uuid,
    document_id: Uuid,
    request_id: Uuid,
    requested_by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<BillBatch> {
    let row = sqlx::query(concat!(
        "INSERT INTO bill_batches (id, org_id, document_id, request_id, requested_by, requested_at)
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING ",
        batch_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(document_id)
    .bind(request_id)
    .bind(requested_by)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(bill_batch(&row))
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_bill_batch_part(
    tx: &mut Tx,
    org_id: Uuid,
    batch_id: Uuid,
    position: i32,
    document_id: Uuid,
    pages: &[i32],
    invoice_number: Option<&str>,
    total_cents: Option<i64>,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO bill_batch_parts (id, org_id, batch_id, position, document_id, pages, invoice_number, total_cents, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(batch_id)
    .bind(position)
    .bind(document_id)
    .bind(pages)
    .bind(invoice_number)
    .bind(total_cents)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A batch's parts, in the order they were laid out.
pub async fn bill_batch_parts(tx: &mut Tx, batch_id: Uuid) -> anyhow::Result<Vec<BillBatchPart>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        part_cols!(),
        " FROM bill_batch_parts WHERE batch_id = $1 ORDER BY position"
    ))
    .bind(batch_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(bill_batch_part).collect())
}

/// Up to `limit` parts still being read, claimed until `now + lease` so no
/// other worker takes them meanwhile, each with who asked for the batch.
pub async fn claim_bill_batch_parts(
    tx: &mut Tx,
    now: DateTime<Utc>,
    lease: chrono::Duration,
    limit: i64,
) -> anyhow::Result<Vec<(BillBatchPart, String)>> {
    let rows = sqlx::query(
        "UPDATE bill_batch_parts p SET claimed_until = $1 + $2
         FROM bill_batches b
         WHERE b.id = p.batch_id AND p.id IN (
             SELECT id FROM bill_batch_parts
             WHERE state = 'reading' AND (claimed_until IS NULL OR claimed_until < $1)
             ORDER BY updated_at, position LIMIT $3 FOR UPDATE SKIP LOCKED)
         RETURNING p.id, p.batch_id, p.position, p.document_id, p.pages, p.invoice_number,
                   p.total_cents, p.state, p.bill_id, p.note, p.attempts, p.updated_at, b.requested_by",
    )
    .bind(now)
    .bind(lease)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    let mut out: Vec<(BillBatchPart, String)> = rows
        .iter()
        .map(|r| (bill_batch_part(r), r.get("requested_by")))
        .collect();
    out.sort_by_key(|(p, _)| (p.batch_id, p.position));
    Ok(out)
}

/// What became of a part; it is no longer claimed.
pub async fn finish_bill_batch_part(
    tx: &mut Tx,
    id: Uuid,
    state: &str,
    bill_id: Option<Uuid>,
    note: Option<&str>,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE bill_batch_parts SET state = $2, bill_id = $3, note = $4, updated_at = $5, claimed_until = NULL
         WHERE id = $1",
    )
    .bind(id)
    .bind(state)
    .bind(bill_id)
    .bind(note)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Not decided this time: try again on a later pass, after a short wait so a
/// part that keeps conflicting can't spin the worker. `failed` counts it as a failed try.
pub async fn release_bill_batch_part(
    tx: &mut Tx,
    id: Uuid,
    failed: bool,
    at: DateTime<Utc>,
) -> anyhow::Result<i32> {
    let row = sqlx::query(
        "UPDATE bill_batch_parts SET claimed_until = $3 + interval '30 seconds', updated_at = $3,
                attempts = attempts + CASE WHEN $2 THEN 1 ELSE 0 END
         WHERE id = $1 RETURNING attempts",
    )
    .bind(id)
    .bind(failed)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("attempts"))
}
pub mod sites;

/// Latest active merge is undone first. Its version identifies the exact imported page IDs.
pub async fn last_merge(tx: &mut Tx, document_id: Uuid) -> anyhow::Result<Option<(Uuid, i32)>> {
    Ok(sqlx::query_as("SELECT id, merge_version FROM documents WHERE merged_into = $1 ORDER BY merge_version DESC LIMIT 1")
        .bind(document_id).fetch_optional(&mut **tx).await?)
}

pub async fn set_merged_into(
    tx: &mut Tx,
    document_id: Uuid,
    target: Option<(Uuid, i32)>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE documents SET merged_into = $2, merge_version = $3,
        status = CASE WHEN $2::uuid IS NULL THEN 'inbox' ELSE 'merged' END WHERE id = $1",
    )
    .bind(document_id)
    .bind(target.map(|t| t.0))
    .bind(target.map(|t| t.1))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Immutable source metadata, without taking write locks on files in the page order.
pub async fn page_sources(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<Document>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        document_cols!(),
        " FROM documents WHERE id = ANY($1)"
    ))
    .bind(ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(document).collect())
}
