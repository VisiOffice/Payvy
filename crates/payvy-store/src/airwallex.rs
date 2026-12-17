//! Airwallex connections: what the key was seen to do, and the approval
//! mode its transfers showed. The client ID and key are sealed in
//! `bank_connections.token_sealed`; nothing in this table is secret.
use super::*;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Details {
    pub connection_id: Uuid,
    /// The account the key logs in as (`x-login-as`), when it reaches
    /// several.
    pub login_as: Option<String>,
    pub can_balances: bool,
    pub can_transactions: bool,
    pub can_beneficiaries: bool,
    pub can_cards: bool,
    /// The Airwallex `DELEGATE` cardholder id used when issuing virtual cards.
    /// Only the opaque id is stored.
    pub delegate_cardholder_id: Option<String>,
    /// `unknown` until Airwallex first answers a transfer, then `allowed`
    /// or `refused`.
    pub transfers: String,
    /// `unknown` until Airwallex first answers a beneficiary schema,
    /// validation or creation, then `allowed` or `refused` (Beneficiaries
    /// Write).
    pub beneficiaries_write: String,
    /// `on`, `off` or `unknown`, from what the latest created transfer did.
    pub approval: String,
    pub unknown_status: Option<String>,
    pub unknown_status_at: Option<DateTime<Utc>>,
    pub checked_at: DateTime<Utc>,
    /// The sealed Airwallex webhook endpoint secret, when a person set one.
    #[serde(skip)]
    pub webhook_secret_sealed: Option<Vec<u8>>,
    /// When the last verified webhook event arrived, if any.
    pub webhook_last_event_at: Option<DateTime<Utc>>,
}

macro_rules! details_cols {
    () => {
        "connection_id, login_as, can_balances, can_transactions, can_beneficiaries, can_cards, delegate_cardholder_id, transfers, beneficiaries_write, approval, unknown_status, unknown_status_at, checked_at, webhook_secret_sealed, webhook_last_event_at"
    };
}

/// What a key can read, as connecting or replacing it found.
#[derive(Debug, Clone, Copy)]
pub struct Abilities {
    pub balances: bool,
    pub transactions: bool,
    pub beneficiaries: bool,
    pub cards: bool,
}

pub async fn insert(
    tx: &mut Tx,
    org: Uuid,
    connection: Uuid,
    login_as: Option<&str>,
    can: Abilities,
    at: DateTime<Utc>,
) -> anyhow::Result<Details> {
    let row = sqlx::query_as::<_, Details>(concat!(
        "INSERT INTO airwallex_connections (connection_id, org_id, login_as, can_balances, can_transactions, can_beneficiaries, can_cards, checked_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING ",
        details_cols!()
    ))
    .bind(connection)
    .bind(org)
    .bind(login_as)
    .bind(can.balances)
    .bind(can.transactions)
    .bind(can.beneficiaries)
    .bind(can.cards)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO airwallex_webhook_routes (connection_id, org_id) VALUES ($1, $2)
         ON CONFLICT (connection_id) DO NOTHING",
    )
    .bind(connection)
    .bind(org)
    .execute(&mut **tx)
    .await?;
    Ok(row)
}

pub async fn get(tx: &mut Tx, connection: Uuid) -> anyhow::Result<Option<Details>> {
    Ok(sqlx::query_as::<_, Details>(concat!(
        "SELECT ",
        details_cols!(),
        " FROM airwallex_connections WHERE connection_id = $1"
    ))
    .bind(connection)
    .fetch_optional(&mut **tx)
    .await?)
}

/// A replaced key: read abilities probed again, and transfers and
/// beneficiary creation unknown until the new key first answers one.
pub async fn set_abilities(
    tx: &mut Tx,
    connection: Uuid,
    can: Abilities,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE airwallex_connections SET can_balances = $2, can_transactions = $3, can_beneficiaries = $4,
             can_cards = $5, transfers = 'unknown', beneficiaries_write = 'unknown', checked_at = $6 WHERE connection_id = $1",
    )
    .bind(connection)
    .bind(can.balances)
    .bind(can.transactions)
    .bind(can.beneficiaries)
    .bind(can.cards)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Stores only the Airwallex `DELEGATE` cardholder id on this connection.
pub async fn set_delegate_cardholder(
    tx: &mut Tx,
    connection: Uuid,
    cardholder_id: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE airwallex_connections SET delegate_cardholder_id = $2 WHERE connection_id = $1",
    )
    .bind(connection)
    .bind(cardholder_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// `allowed` or `refused`, from Airwallex's answer to a transfer.
pub async fn set_transfers(tx: &mut Tx, connection: Uuid, value: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE airwallex_connections SET transfers = $2 WHERE connection_id = $1")
        .bind(connection)
        .bind(value)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// `allowed` or `refused`, from Airwallex's answer to a beneficiary call.
pub async fn set_beneficiaries_write(
    tx: &mut Tx,
    connection: Uuid,
    value: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE airwallex_connections SET beneficiaries_write = $2 WHERE connection_id = $1",
    )
    .bind(connection)
    .bind(value)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// `on` or `off`, from the status a newly created transfer had.
pub async fn set_approval(tx: &mut Tx, connection: Uuid, value: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE airwallex_connections SET approval = $2 WHERE connection_id = $1")
        .bind(connection)
        .bind(value)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn flag_unknown_status(
    tx: &mut Tx,
    connection: Uuid,
    status: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE airwallex_connections SET unknown_status = $2, unknown_status_at = $3 WHERE connection_id = $1",
    )
    .bind(connection)
    .bind(status)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A payment (or every member of a group) gets the bank's own word for
/// where it stands.
pub async fn set_bank_status(
    tx: &mut Tx,
    payment: Option<Uuid>,
    group: Option<Uuid>,
    status: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(id) = payment {
        sqlx::query("UPDATE payments SET bank_status = $2 WHERE id = $1")
            .bind(id)
            .bind(status)
            .execute(&mut **tx)
            .await?;
    }
    if let Some(id) = group {
        sqlx::query("UPDATE payment_groups SET bank_status = $2 WHERE id = $1")
            .bind(id)
            .bind(status)
            .execute(&mut **tx)
            .await?;
        sqlx::query("UPDATE payments SET bank_status = $2 WHERE group_id = $1")
            .bind(id)
            .bind(status)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// An Airwallex payment a person should look at.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Notice {
    pub payment_id: Uuid,
    pub group_id: Option<Uuid>,
    pub bill_id: Uuid,
    pub vendor_id: Uuid,
    pub invoice_number: String,
    pub amount_cents: i64,
    pub status: String,
    pub bank_status: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Airwallex payments waiting on a person: still `submitting` since before
/// `stale_before` (never POSTed again; check Airwallex), a request_id
/// Airwallex holds for a different transfer, or a transfer Airwallex can't
/// fund (`OVERDUE`). One row per bank payment.
pub async fn notices(tx: &mut Tx, stale_before: DateTime<Utc>) -> anyhow::Result<Vec<Notice>> {
    Ok(sqlx::query_as::<_, Notice>(
        "SELECT DISTINCT ON (coalesce(p.group_id, p.id))
                p.id AS payment_id, p.group_id, p.bill_id, b.vendor_id, b.invoice_number,
                coalesce(g.amount_cents, p.amount_cents) AS amount_cents, p.status, p.bank_status,
                p.created_at
           FROM payments p
           JOIN bank_connections c ON c.id = p.connection_id
           JOIN bills b ON b.id = p.bill_id
           LEFT JOIN payment_groups g ON g.id = p.group_id
          WHERE c.provider = 'airwallex'
            AND ((p.status = 'submitting' AND (p.created_at <= $1 OR p.bank_status = 'request_id_mismatch'))
                 OR (p.status = 'pending' AND p.bank_status = 'OVERDUE'))
          ORDER BY coalesce(p.group_id, p.id), p.id",
    )
    .bind(stale_before)
    .fetch_all(&mut **tx)
    .await?)
}

/// Records the destination fingerprint a proposal was made for; accepting
/// the proposal accepts that destination.
pub async fn set_payee_fingerprint(
    tx: &mut Tx,
    payee: Uuid,
    fingerprint: &str,
) -> anyhow::Result<Payee> {
    let r = sqlx::query(concat!(
        "UPDATE vendor_payees SET destination_fingerprint = $2 WHERE id = $1 RETURNING ",
        payee_cols!()
    ))
    .bind(payee)
    .bind(fingerprint)
    .fetch_one(&mut **tx)
    .await?;
    Ok(super::payee(&r))
}

/// Seals a new webhook endpoint secret on the connection. Clearing the
/// last-event time is left to the caller: a replaced secret starts fresh.
pub async fn set_webhook_secret(
    tx: &mut Tx,
    org: Uuid,
    connection: Uuid,
    sealed: &[u8],
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE airwallex_connections SET webhook_secret_sealed = $2, webhook_last_event_at = NULL WHERE connection_id = $1",
    )
    .bind(connection)
    .bind(sealed)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO airwallex_webhook_routes (connection_id, org_id) VALUES ($1, $2)
         ON CONFLICT (connection_id) DO NOTHING",
    )
    .bind(connection)
    .bind(org)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Records a verified webhook event once. `true` when this delivery is
/// the first for its event id (and stamps the connection's last-event
/// time); repeats change nothing.
pub async fn record_webhook_event(
    tx: &mut Tx,
    org: Uuid,
    connection: Uuid,
    event_id: &str,
    name: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let inserted = sqlx::query(
        "INSERT INTO airwallex_webhook_events (connection_id, org_id, event_id, name, received_at)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (connection_id, event_id) DO NOTHING",
    )
    .bind(connection)
    .bind(org)
    .bind(event_id)
    .bind(name)
    .bind(at)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if inserted == 1 {
        sqlx::query(
            "UPDATE airwallex_connections SET webhook_last_event_at = $2 WHERE connection_id = $1",
        )
        .bind(connection)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    }
    Ok(inserted == 1)
}

/// How many distinct verified events this connection has recorded.
pub async fn webhook_event_count(tx: &mut Tx, connection: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*)::bigint FROM airwallex_webhook_events WHERE connection_id = $1",
    )
    .bind(connection)
    .fetch_one(&mut **tx)
    .await?)
}

/// Payments a transfer event may be about: the one whose Airwallex
/// transfer id matches, or whose attempt (`request_id`, stored on the
/// payment and also its idempotency key before the first answer is
/// recorded) matches when the transfer id is not recorded yet.
pub async fn payments_for_transfer(
    tx: &mut Tx,
    connection: Uuid,
    transfer_id: Option<&str>,
    request_id: Option<&str>,
) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT id FROM payments WHERE connection_id = $1 AND nacha_batch_id IS NULL
           AND (($2::text IS NOT NULL AND transaction_id = $2)
                OR ($3::text IS NOT NULL AND (request_id = $3 OR idempotency_key = $3)))
         ORDER BY created_at",
    )
    .bind(connection)
    .bind(transfer_id)
    .bind(request_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(|r| r.get("id")).collect())
}

impl Store {
    /// The company a webhook connection belongs to, for the unauthenticated
    /// `/webhooks/airwallex/{connection}` route. The routing table holds
    /// only ids; everything after this runs in an org-scoped transaction.
    pub async fn airwallex_org_for_connection(
        &self,
        connection: Uuid,
    ) -> anyhow::Result<Option<Uuid>> {
        let org: Option<Uuid> = sqlx::query_scalar(
            "SELECT org_id FROM airwallex_webhook_routes WHERE connection_id = $1",
        )
        .bind(connection)
        .fetch_optional(&self.pool)
        .await?;
        Ok(org)
    }
}
