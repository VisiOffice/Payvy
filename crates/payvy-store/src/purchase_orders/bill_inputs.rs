//! Raw inputs for list evaluation, scoped to the bills in this read transaction.
//! The command and domain layers still decide every workflow and PO rule.
use super::*;
use crate::{Bill, cards};
use std::collections::{HashMap, HashSet};

pub struct CountingDispute {
    pub withheld: i64,
    pub latest_cents: i64,
    pub reason: String,
}

#[derive(Default)]
pub struct BillInputs {
    pub enabled: bool,
    pub allocations: HashMap<Uuid, Vec<Allocation>>,
    pub pos: HashMap<Uuid, PurchaseOrder>,
    pub policies: HashMap<Uuid, PolicyVersion>,
    pub funding: HashMap<Uuid, Vec<FundingRow>>,
    pub signalled: HashSet<Uuid>,
    pub settled: HashMap<Uuid, OutsidePayment>,
    pub declarations: HashMap<Uuid, Vec<OutsidePayment>>,
    pub peers: HashMap<Uuid, Vec<PoOpenBill>>,
    pub cards: HashMap<Uuid, Vec<cards::VendorCard>>,
    pub sites: HashMap<Uuid, crate::sites::Site>,
    pub site_rows: HashMap<Uuid, Vec<crate::sites::PeriodRow>>,
    pub card_sites: HashMap<Uuid, Vec<Uuid>>,
    pub card_pos: HashMap<Uuid, Vec<Uuid>>,
    pub disputed: HashMap<Uuid, CountingDispute>,
    pub overrides: HashMap<Uuid, Vec<Override>>,
    pub settings: HashMap<Uuid, VendorSettings>,
    pub available: HashMap<Uuid, i64>,
    pub po_lines: HashMap<Uuid, Vec<PoLine>>,
    pub stakes: HashMap<Uuid, Vec<AllocatedBill>>,
}

impl BillInputs {
    pub async fn load(tx: &mut Tx, bills: &[&Bill], funding_only: &[Uuid]) -> anyhow::Result<Self> {
        let ids: Vec<_> = bills.iter().map(|b| b.id).collect();
        let vendors: Vec<_> = bills.iter().map(|b| b.vendor_id).collect();
        let policy_ids: Vec<_> = bills.iter().filter_map(|b| b.policy_version_id).collect();
        let mut out = Self::default();
        if ids.is_empty() && funding_only.is_empty() {
            return Ok(out);
        }
        let allocation_ids: Vec<_> = ids.iter().chain(funding_only).copied().collect();
        let rows = sqlx::query("SELECT * FROM po_allocations WHERE bill_id=ANY($1) AND state <> 'released' ORDER BY created_at,seq")
            .bind(&allocation_ids).fetch_all(&mut **tx).await?;
        for r in rows {
            out.allocations
                .entry(r.get("bill_id"))
                .or_default()
                .push(alloc(&r));
        }
        let mut po_ids: Vec<_> = ids
            .iter()
            .filter_map(|id| out.allocations.get(id))
            .flatten()
            .map(|a| a.po_id)
            .collect();
        let rows = sqlx::query(concat!(
            "SELECT ",
            outside_payment_cols!(),
            " FROM po_outside_payments WHERE bill_id=ANY($1) OR
              (po_id=ANY($2) AND status IN ('declared','confirmed') AND bill_id IS NULL)
              ORDER BY declared_at,id"
        ))
        .bind(&ids)
        .bind(&po_ids)
        .fetch_all(&mut **tx)
        .await?;
        for row in rows {
            let declaration = outside_payment(&row);
            if let Some(id) = declaration.bill_id {
                po_ids.push(declaration.po_id);
                out.settled.insert(id, declaration);
            } else {
                out.declarations
                    .entry(declaration.po_id)
                    .or_default()
                    .push(declaration);
            }
        }
        po_ids.extend(
            funding_only
                .iter()
                .filter_map(|id| out.allocations.get(id))
                .flatten()
                .map(|a| a.po_id),
        );
        po_ids.sort_unstable();
        po_ids.dedup();
        for r in sqlx::query(po_query!(" WHERE p.id=ANY($1)"))
            .bind(&po_ids)
            .fetch_all(&mut **tx)
            .await?
        {
            out.pos.insert(r.get("id"), po(&r));
        }
        for row in funding_for_pos(tx, &po_ids).await? {
            out.funding.entry(row.po_id).or_default().push(row);
        }
        out.signalled = sqlx::query_scalar(
            "SELECT DISTINCT bill_id FROM signals WHERE bill_id=ANY($1) AND key='customer_funded'",
        )
        .bind(&allocation_ids)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .collect();
        if bills.is_empty() {
            return Ok(out);
        }
        out.enabled = company_settings(tx).await?.enabled;
        for r in sqlx::query(concat!(
            "SELECT ",
            policy_cols!(),
            " FROM vendor_po_policies WHERE id=ANY($1)"
        ))
        .bind(&policy_ids)
        .fetch_all(&mut **tx)
        .await?
        {
            out.policies.insert(r.get("id"), policy_version(&r));
        }
        if out
            .policies
            .values()
            .any(|p| p.site_expectation == "enforce")
        {
            let ids: Vec<_> = out.pos.values().filter_map(|p| p.site_id).collect();
            if !ids.is_empty() {
                for s in crate::sites::by_ids(tx, &ids).await? {
                    out.sites.insert(s.id, s);
                }
                for r in crate::sites::period_rows(tx, &ids).await? {
                    out.site_rows.entry(r.site_id).or_default().push(r);
                }
            }
        }
        let declared_pos: Vec<_> = out.declarations.keys().copied().collect();
        let mut disputed_ids = ids.clone();
        let rows=sqlx::query("SELECT DISTINCT a.po_id,b.id,b.amount_cents,b.invoice_number FROM po_allocations a JOIN purchase_orders p ON p.id=a.po_id
            JOIN bills b ON b.id=a.bill_id AND b.vendor_id=p.vendor_id WHERE a.po_id=ANY($1) AND a.state<>'released' AND b.state='open'
            AND NOT EXISTS(SELECT 1 FROM po_outside_payments d WHERE d.bill_id=b.id) ORDER BY a.po_id,b.id")
            .bind(&declared_pos).fetch_all(&mut **tx).await?;
        for r in rows {
            let bill_id = r.get("id");
            disputed_ids.push(bill_id);
            out.peers
                .entry(r.get("po_id"))
                .or_default()
                .push(PoOpenBill {
                    bill_id,
                    amount_cents: r.get("amount_cents"),
                    invoice_number: r.get("invoice_number"),
                });
        }
        let rows=sqlx::query("SELECT DISTINCT ON(bill_id) bill_id,sum(disputed_cents) OVER(PARTITION BY bill_id)::bigint AS withheld,disputed_cents,reason
                FROM bill_disputes WHERE bill_id=ANY($1) AND (status='open' OR outcome IN ('written_off','credited') OR remainder_bill_id IS NOT NULL)
                ORDER BY bill_id,(status='open') DESC,opened_at DESC")
            .bind(&disputed_ids).fetch_all(&mut **tx).await?;
        for r in rows {
            out.disputed.insert(
                r.get("bill_id"),
                CountingDispute {
                    withheld: r.get("withheld"),
                    latest_cents: r.get("disputed_cents"),
                    reason: r.get("reason"),
                },
            );
        }
        let mut card_ids = Vec::new();
        for card in cards::live_cards_for_vendors(tx, &vendors).await? {
            card_ids.push(card.id);
            out.cards.entry(card.vendor_id).or_default().push(card);
        }
        let links=sqlx::query_as::<_,(Uuid,Uuid)>("SELECT vendor_card_id,po_id FROM vendor_card_pos WHERE vendor_card_id=ANY($1) ORDER BY po_id")
            .bind(&card_ids).fetch_all(&mut **tx).await?;
        for (card, po) in links {
            out.card_pos.entry(card).or_default().push(po);
        }
        for (card, site) in sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT vendor_card_id,site_id FROM vendor_card_sites WHERE vendor_card_id=ANY($1)",
        )
        .bind(&card_ids)
        .fetch_all(&mut **tx)
        .await?
        {
            out.card_sites.entry(card).or_default().push(site);
        }
        if out.enabled {
            for r in sqlx::query(
                "SELECT * FROM po_overrides WHERE bill_id=ANY($1) ORDER BY created_at DESC",
            )
            .bind(&ids)
            .fetch_all(&mut **tx)
            .await?
            {
                out.overrides
                    .entry(r.get("bill_id"))
                    .or_default()
                    .push(bill_override(&r));
            }
        }
        // A bill with no override cannot be permitted by one. Only the rest
        // need coverage, policy and quantity evidence for override validation.
        if !out.overrides.is_empty() {
            out.load_override_inputs(tx, bills).await?;
        }
        Ok(out)
    }

    async fn load_override_inputs(&mut self, tx: &mut Tx, bills: &[&Bill]) -> anyhow::Result<()> {
        let affected: Vec<_> = bills
            .iter()
            .filter(|b| self.overrides.contains_key(&b.id))
            .collect();
        let vendors: Vec<_> = affected.iter().map(|b| b.vendor_id).collect();
        for r in sqlx::query("SELECT * FROM vendor_po_settings WHERE vendor_id=ANY($1)")
            .bind(&vendors)
            .fetch_all(&mut **tx)
            .await?
        {
            self.settings.insert(
                r.get("vendor_id"),
                VendorSettings {
                    require_po: r.get("require_po"),
                    require_funding: r.get("require_funding"),
                    overage_cents_cap: r.get("overage_cents_cap"),
                    overage_percent_bp: r.get("overage_percent_bp"),
                },
            );
        }
        let rows=sqlx::query("SELECT p.vendor_id,r.authorized_cents,r.allowance_cents,
            coalesce(sum(a.amount_cents) FILTER(WHERE a.state='reserved'),0)::bigint AS reserved,
            coalesce(sum(a.amount_cents) FILTER(WHERE a.state='consumed'),0)::bigint AS consumed
            FROM purchase_orders p LEFT JOIN LATERAL (SELECT authorized_cents,allowance_cents FROM po_revisions WHERE po_id=p.id ORDER BY revision DESC LIMIT 1) r ON true
            LEFT JOIN po_allocations a ON a.po_id=p.id WHERE p.vendor_id=ANY($1) AND p.status='active'
            GROUP BY p.id,r.authorized_cents,r.allowance_cents").bind(&vendors).fetch_all(&mut **tx).await?;
        for r in rows {
            let amounts = Amounts {
                authorized_cents: r
                    .get::<Option<i64>, _>("authorized_cents")
                    .unwrap_or_default(),
                allowance_cents: r
                    .get::<Option<i64>, _>("allowance_cents")
                    .unwrap_or_default(),
                reserved_cents: r.get("reserved"),
                consumed_cents: r.get("consumed"),
            };
            *self.available.entry(r.get("vendor_id")).or_default() += amounts.available_cents();
        }
        let mut po_ids: Vec<_> = affected
            .iter()
            .filter(|b| {
                b.policy_version_id
                    .and_then(|id| self.policies.get(&id))
                    .is_some_and(|p| p.quantity_matching == "enforce")
            })
            .flat_map(|b| {
                self.allocations
                    .get(&b.id)
                    .into_iter()
                    .flatten()
                    .map(|a| a.po_id)
            })
            .collect();
        po_ids.sort_unstable();
        po_ids.dedup();
        let revs: Vec<_> = po_ids
            .iter()
            .filter_map(|id| self.pos.get(id)?.revision.as_ref().map(|r| r.id))
            .collect();
        for r in sqlx::query("SELECT * FROM po_lines WHERE revision_id=ANY($1) ORDER BY position")
            .bind(&revs)
            .fetch_all(&mut **tx)
            .await?
        {
            self.po_lines
                .entry(r.get("revision_id"))
                .or_default()
                .push(po_line(&r));
        }
        self.stakes = allocated_lines_by_po(tx, &po_ids).await?;
        Ok(())
    }
}
