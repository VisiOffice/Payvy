//! Sparse adjustments shared by payment, matching and paged bill reads.
use crate::Tx;
use payvy_domain::bills::payable_cents;
use uuid::Uuid;

#[derive(Clone)]
pub struct Payable {
    pub disputed_cents: i64,
    pub credited_cents: i64,
    pub payable_cents: i64,
    pub credited_dispute: bool,
    pub dispute_reason: Option<String>,
    pub credit_number: Option<String>,
}

impl Payable {
    pub fn invoiced(amount: i64) -> Self {
        Self {
            disputed_cents: 0,
            credited_cents: 0,
            payable_cents: amount,
            credited_dispute: false,
            dispute_reason: None,
            credit_number: None,
        }
    }
}

/// At most one dispute counts per bill. Aggregate each source independently
/// so two applications never multiply a dispute. A credit number identifies
/// a live memo for the automatic-release reason, even when several apply.
pub async fn adjusted_bills(
    tx: &mut Tx,
    ids: Option<&[Uuid]>,
) -> anyhow::Result<Vec<(Uuid, Payable)>> {
    let rows = sqlx::query_as::<_, (Uuid, i64, i64, i64, Option<String>, Option<String>, bool)>(
        "WITH reductions AS (
           SELECT bill_id, disputed_cents AS disputed, 0::bigint AS credited, reason, NULL::text AS number, outcome IS NOT DISTINCT FROM 'credited' AS credited_dispute
           FROM bill_disputes WHERE ($1::uuid[] IS NULL OR bill_id=ANY($1))
             AND (status='open' OR outcome IN ('written_off','credited') OR remainder_bill_id IS NOT NULL)
           UNION ALL
           SELECT a.bill_id, 0, a.amount_cents, NULL, c.credit_number, false
           FROM vendor_credit_applications a JOIN vendor_credits c ON c.id=a.credit_id JOIN bills bc ON bc.id=a.bill_id AND bc.currency=c.currency
           WHERE a.removed_at IS NULL AND ($1::uuid[] IS NULL OR a.bill_id=ANY($1))
         )
         SELECT b.id,b.amount_cents,sum(r.disputed)::bigint,sum(r.credited)::bigint,min(r.reason),min(r.number),bool_or(r.credited_dispute)
         FROM reductions r JOIN bills b ON b.id=r.bill_id GROUP BY b.id"
    ).bind(ids).fetch_all(&mut **tx).await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, invoiced, disputed, credited, reason, number, credited_dispute)| {
                (
                    id,
                    Payable {
                        disputed_cents: disputed,
                        credited_cents: credited,
                        payable_cents: payable_cents(invoiced, disputed, credited),
                        credited_dispute,
                        dispute_reason: reason,
                        credit_number: number,
                    },
                )
            },
        )
        .collect())
}

pub async fn adjusted_payables(
    tx: &mut Tx,
    ids: Option<&[Uuid]>,
) -> anyhow::Result<(Vec<Uuid>, Vec<i64>)> {
    Ok(adjusted_bills(tx, ids)
        .await?
        .into_iter()
        .map(|(id, amounts)| (id, amounts.payable_cents))
        .unzip())
}
