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
}

/// What a key can read, as connecting or replacing it found.
#[derive(Debug, Clone, Copy)]
pub struct Abilities {
    pub balances: bool,
    pub transactions: bool,
    pub beneficiaries: bool,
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
        "INSERT INTO airwallex_connections (connection_id, org_id, login_as, can_balances, can_transactions, can_beneficiaries, checked_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING ",
        "connection_id, login_as, can_balances, can_transactions, can_beneficiaries, transfers, beneficiaries_write, approval, unknown_status, unknown_status_at, checked_at"
    ))
    .bind(connection)
    .bind(org)
    .bind(login_as)
    .bind(can.balances)
    .bind(can.transactions)
    .bind(can.beneficiaries)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row)
}

pub async fn get(tx: &mut Tx, connection: Uuid) -> anyhow::Result<Option<Details>> {
    Ok(sqlx::query_as::<_, Details>(concat!(
        "SELECT ",
        "connection_id, login_as, can_balances, can_transactions, can_beneficiaries, transfers, beneficiaries_write, approval, unknown_status, unknown_status_at, checked_at",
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
             transfers = 'unknown', beneficiaries_write = 'unknown', checked_at = $5 WHERE connection_id = $1",
    )
    .bind(connection)
    .bind(can.balances)
    .bind(can.transactions)
    .bind(can.beneficiaries)
    .bind(at)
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
