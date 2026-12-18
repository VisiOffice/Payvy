use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use store::bill_list::{self as query, Entry, Filter, Position, Sort};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    tab: Option<ListTab>,
    state: Option<State>,
    status: Option<String>,
    vendor_id: Option<Uuid>,
    /// Compared by invoice key, as duplicate detection does.
    invoice_number: Option<String>,
    #[serde(default)]
    mine: bool,
    limit: Option<usize>,
    q: Option<String>,
    vendor_ids: Option<Vec<Uuid>>,
    statuses: Option<Vec<String>>,
    states: Option<Vec<State>>,
    date_field: Option<String>,
    date_from: Option<NaiveDate>,
    date_to: Option<NaiveDate>,
    min_cents: Option<i64>,
    max_cents: Option<i64>,
    sort: Option<Sort>,
    cursor: Option<String>,
    #[serde(default)]
    counts: bool,
    custom: Option<Value>,
    /// With mine: also bills waiting on you that the approval rules keep
    /// you from approving (the inbox shows them as waiting on others).
    #[serde(skip)]
    include_blocked: bool,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ListTab {
    Open,
    InPayment,
}

const CEILING: usize = 5000;

#[derive(Default, Clone, Serialize)]
struct Total {
    count: i64,
    /// Sum when every bill shares one currency; 0 when mixed (never a
    /// cross-currency sum). Grouped sums are in `by_currency`, which the
    /// list returns beside `total`/`tabs`, keeping this shape unchanged.
    total_cents: i64,
    #[serde(skip)]
    currency: Option<String>,
    #[serde(skip)]
    by_currency: Vec<CurrencyTotal>,
}

#[derive(Clone, Serialize)]
struct CurrencyTotal {
    currency: String,
    count: i64,
    total_cents: i64,
}

impl Total {
    fn add_currency(&mut self, currency: &str, count: i64, cents: i64) -> Result<(), CommandError> {
        self.count += count;
        if let Some(row) = self.by_currency.iter_mut().find(|r| r.currency == currency) {
            row.count += count;
            row.total_cents = row.total_cents.checked_add(cents).ok_or_else(|| {
                CommandError::Invalid("list total exceeds integer cents range".into())
            })?;
        } else {
            self.by_currency.push(CurrencyTotal {
                currency: currency.to_owned(),
                count,
                total_cents: cents,
            });
        }
        self.currency = match self.by_currency.as_slice() {
            [only] => Some(only.currency.clone()),
            _ => None,
        };
        self.total_cents = match self.by_currency.as_slice() {
            [only] => only.total_cents,
            _ => 0,
        };
        Ok(())
    }
}

fn permitted_state(input: &List, state: State) -> bool {
    input.state.is_none_or(|s| s == state)
        && input.states.as_ref().is_none_or(|ss| ss.contains(&state))
}

fn permitted_status(input: &List, status: &str) -> bool {
    input.status.as_deref().is_none_or(|s| s == status)
        && input
            .statuses
            .as_ref()
            .is_none_or(|ss| ss.iter().any(|s| s == status))
}

pub(super) fn group_by_bill<T>(rows: Vec<(Uuid, T)>) -> HashMap<Uuid, Vec<T>> {
    let mut by_bill = HashMap::new();
    for (id, row) in rows {
        by_bill.entry(id).or_insert_with(Vec::new).push(row);
    }
    by_bill
}

#[derive(Default)]
struct Evaluated {
    progress: HashMap<Uuid, Progress>,
    matches: Vec<Uuid>,
    still_open: Vec<Uuid>,
}

async fn matching_open(
    cx: &mut Cx<'_>,
    input: &List,
    candidates: &[Entry],
    workflow_window: usize,
    tabs: &mut HashMap<&str, Total>,
) -> Result<Evaluated, CommandError> {
    let mut result = Evaluated::default();
    let ids: Vec<_> = candidates.iter().map(|r| r.bill.id).collect();
    let workflow_ids: Vec<_> = candidates
        .iter()
        .filter_map(|r| r.bill.workflow_id)
        .collect();
    let workflows: HashMap<_, _> = store::workflows_by_id(&mut cx.tx, &workflow_ids)
        .await?
        .into_iter()
        .collect();
    let default = Workflow::builtin_default();
    let (a, s) = store::facts(&mut cx.tx, &ids).await?;
    let approvals = group_by_bill(a);
    let signals = group_by_bill(s);
    let mut pay_inputs = Vec::new();
    let mut funding_only = Vec::new();
    for (index, entry) in candidates.iter().enumerate() {
        let bill = &entry.bill;
        let wf = bill
            .workflow_id
            .and_then(|id| workflows.get(&id))
            .unwrap_or(&default);
        if index < workflow_window
            && (input.mine
                || automatic_step_can_apply(wf, bill)
                || (bill.released_at.is_none() && bill.release_by_person))
        {
            pay_inputs.push(bill);
        } else if needs_po_funding(wf, signals.get(&bill.id).map_or(&[], Vec::as_slice))
            || needs_po_period_ends(wf)
        {
            funding_only.push(bill);
        }
    }
    cx.bill_inputs = Some(
        store::purchase_orders::bill_inputs::BillInputs::load(
            &mut cx.tx,
            &pay_inputs,
            &funding_only,
        )
        .await?,
    );
    let vendor_ids: Vec<Uuid> = candidates.iter().map(|r| r.bill.vendor_id).collect();
    cx.auto_pay_holds = Some(super::auto_pay_holds(cx, &vendor_ids).await?);
    let candidate_bills: Vec<&Bill> = candidates.iter().map(|r| &r.bill).collect();
    cx.rule_cache = Some(super::super::rules::RuleCache::load(cx, &candidate_bills, &[]).await?);
    let limits = store::auto_pay_limits(&mut cx.tx).await?;
    let duties = if input.mine && !input.include_blocked {
        Some(duties(cx, &ids).await?)
    } else {
        None
    };
    for (index, r) in candidates.iter().enumerate() {
        let b = &r.bill;
        let wf = b
            .workflow_id
            .and_then(|id| workflows.get(&id))
            .unwrap_or(&default);
        let approvals = approvals.get(&b.id).map_or(&[][..], Vec::as_slice);
        let signals = signals.get(&b.id).map_or(&[][..], Vec::as_slice);
        let p = evaluate(
            cx,
            b,
            wf,
            approvals,
            signals,
            limits.for_vendor(b.vendor_id),
        )
        .await?;
        let p = result.progress.entry(b.id).or_insert(p);
        let status = status_name(p);
        if b.released_at.is_some() && status != "released" {
            result.still_open.push(b.id);
        }
        let tab = match status {
            "awaiting_approval" => "awaiting_approval",
            "awaiting_release" | "ready_to_pay" => "ready_to_pay",
            _ => "",
        };
        if input.counts && !tab.is_empty() && index < workflow_window {
            tabs.entry(tab)
                .or_default()
                .add_currency(&r.bill.currency, 1, r.payable)?;
        }
        if index >= workflow_window || !permitted_status(input, status) {
            continue;
        }
        if input.mine {
            if !waits_on(&p.status, &cx.actor.name) {
                continue;
            }
            match p.status {
                Status::AwaitingApproval { .. }
                    if !cx.can("bill.approve")
                        || duties
                            .as_ref()
                            .and_then(|d| turn(cx, d, b, wf, p, approvals))
                            .is_some_and(|t| !t.can_approve) =>
                {
                    continue;
                }
                Status::AwaitingRelease { .. }
                    if !can_release(cx, &p.status)
                        || (!input.include_blocked
                            && super::super::purchase_orders::release_blocked_for(
                                cx,
                                b,
                                &cx.actor.name,
                            )
                            .await?) =>
                {
                    continue;
                }
                _ => {}
            }
        }
        result.matches.push(b.id);
    }
    Ok(result)
}

async fn sql_filter(
    cx: &mut Cx<'_>,
    input: &List,
    after: Option<&Position>,
) -> Result<Filter, CommandError> {
    let date_field = input.date_field.clone().unwrap_or_else(|| "invoice".into());
    if !matches!(date_field.as_str(), "invoice" | "paid" | "due" | "received")
        || input
            .date_from
            .zip(input.date_to)
            .is_some_and(|(a, b)| a > b)
        || input
            .min_cents
            .zip(input.max_cents)
            .is_some_and(|(a, b)| a > b)
        || input.min_cents.is_some_and(|n| n < 0)
        || input.max_cents.is_some_and(|n| n < 0)
    {
        return Err(CommandError::Invalid(
            "invalid date or amount filter".into(),
        ));
    }
    let vendors = match input.vendor_id {
        Some(id) => Some(
            input
                .vendor_ids
                .as_ref()
                .is_none_or(|v| v.contains(&id))
                .then_some(id)
                .into_iter()
                .collect(),
        ),
        None => input.vendor_ids.clone(),
    };
    let cf_defs = super::super::custom_fields::load_defs(cx).await?;
    let custom = super::super::custom_fields::parse_filter(
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Bill,
        input.custom.as_ref(),
    )?;
    let custom_text_keys = payvy_domain::custom_fields::text_keys_for(
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Bill,
    );
    // Received is an instant. Bound it by local midnights (the end date is inclusive).
    let (from, to, received_from, received_before) = if date_field == "received" {
        (
            None,
            None,
            input.date_from.map(|d| cx.start_of_day(d)).transpose()?,
            input
                .date_to
                .and_then(|d| d.succ_opt())
                .map(|d| cx.start_of_day(d))
                .transpose()?,
        )
    } else {
        (input.date_from, input.date_to, None, None)
    };
    Ok(Filter {
        recorded: None,
        still_open: Vec::new(),
        vendors,
        invoice: input.invoice_number.as_deref().map(rules::invoice_key),
        q: input
            .q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
        date_field,
        from,
        to,
        received_from,
        received_before,
        min: input.min_cents,
        max: input.max_cents,
        through: match after {
            Some(p) => p.through,
            None => query::list_time(&mut cx.tx).await?,
        },
        adjustments: store::payables::adjusted_payables(&mut cx.tx, None).await?,
        custom_text_keys,
        custom,
    })
}

/// The inbox has no Load more control. Scan all open bills in received order,
/// evaluating and hydrating one page at a time in the same database snapshot.
pub(in crate::commands) async fn inbox_rows(cx: &mut Cx<'_>) -> Result<Vec<Value>, CommandError> {
    let result = inbox_rows_inner(cx).await;
    cx.bill_inputs = None;
    cx.auto_pay_holds = None;
    cx.rule_cache = None;
    result
}

async fn inbox_rows_inner(cx: &mut Cx<'_>) -> Result<Vec<Value>, CommandError> {
    const PAGE: i64 = 500;
    if !cx.can("bill.approve") && !cx.can("bill.release") {
        return Ok(Vec::new());
    }
    let input = List {
        mine: true,
        include_blocked: true,
        ..List::default()
    };
    let filter = sql_filter(cx, &input, None).await?;
    let open = [String::from("open")];
    let mut after = None;
    let mut rows = Vec::new();
    loop {
        let candidates = query::page(
            &mut cx.tx,
            &filter,
            Some(&open),
            None,
            Sort::ReceivedDesc,
            after.as_ref(),
            PAGE,
        )
        .await?;
        if candidates.is_empty() {
            return Ok(rows);
        }
        let more = candidates.len() == PAGE as usize;
        after = candidates.last().map(|entry| entry.position.clone());
        let window = candidates.len();
        let mut evaluated =
            matching_open(cx, &input, &candidates, window, &mut HashMap::new()).await?;
        let mine: Vec<_> = candidates
            .into_iter()
            .filter(|entry| evaluated.matches.contains(&entry.bill.id))
            .collect();
        if !mine.is_empty() {
            rows.extend(list_rows(cx, &mine, &mut evaluated.progress).await?);
        }
        if !more {
            return Ok(rows);
        }
    }
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let result = list_inner(cx, input).await;
    cx.bill_inputs = None;
    cx.auto_pay_holds = None;
    cx.rule_cache = None;
    result
}

async fn list_inner(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let sort = input.sort.unwrap_or_default();
    let after = input
        .cursor
        .as_ref()
        .map(|s| {
            URL_SAFE_NO_PAD
                .decode(s)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Position>(&bytes).ok())
                .filter(|p| p.sort == sort && p.valid())
                .ok_or_else(|| CommandError::Invalid("invalid cursor for this sort".into()))
        })
        .transpose()?;
    if (input.mine || input.status.is_some()) && input.state.is_some_and(|s| s != State::Open) {
        return Err(CommandError::Invalid(
            "status and mine only apply to open bills".into(),
        ));
    }
    let mut f = sql_filter(cx, &input, after.as_ref()).await?;
    let derived = input.mine
        || input.status.is_some()
        || input
            .statuses
            .as_ref()
            .is_some_and(|ss| ss.iter().any(|s| State::parse(s).is_none()));
    let mut tabs: HashMap<_, _> = [
        "open",
        "all",
        "awaiting_approval",
        "ready_to_pay",
        "released",
        "paid",
    ]
    .into_iter()
    .map(|t| (t, Total::default()))
    .collect();
    let mut truncated = false;
    let mut open_ids = None;
    let open = [String::from("open")];
    let mut evaluated = Evaluated::default();
    let needs_status_window = input.counts || (derived && permitted_state(&input, State::Open));
    let mut candidates = if needs_status_window {
        query::page(
            &mut cx.tx,
            &f,
            Some(&open),
            None,
            Sort::ReceivedDesc,
            None,
            (CEILING + 1) as i64,
        )
        .await?
    } else {
        Vec::new()
    };
    if candidates.len() > CEILING {
        truncated = true;
        candidates.truncate(CEILING);
    }
    let workflow_window = candidates.len();
    if (input.counts || input.tab.is_some()) && (truncated || !needs_status_window) {
        // Recorded releases with earlier workflow steps can still be waiting
        // (e.g. withdrawn PO funding). The primary tabs must partition these
        // exactly even beyond the narrower workflow-status window.
        let already_read: Vec<_> = candidates.iter().map(|e| e.bill.id).collect();
        let builtin = Workflow::builtin_default();
        candidates.extend(
            query::releases_with_prerequisites(
                &mut cx.tx,
                &f,
                &already_read,
                builtin.steps.len() > 1,
            )
            .await?,
        );
    }
    if !candidates.is_empty() {
        evaluated = matching_open(cx, &input, &candidates, workflow_window, &mut tabs).await?;
    }
    if derived {
        open_ids = Some(evaluated.matches);
    }
    f.still_open = evaluated.still_open;
    let states: Vec<_> = [State::Open, State::Paid, State::Void, State::Rejected]
        .into_iter()
        .filter(|&s| {
            (input.tab.is_none() || s == State::Open)
                && permitted_state(&input, s)
                && if s == State::Open {
                    derived || input.statuses.is_none()
                } else {
                    !input.mine && input.status.is_none() && permitted_status(&input, s.as_str())
                }
        })
        .map(|s| s.as_str().to_owned())
        .collect();
    if input.counts {
        for (s, currency, n, cents) in query::totals(&mut cx.tx, &f, None, None).await? {
            tabs.get_mut("all")
                .unwrap()
                .add_currency(&currency, n, cents)?;
            if let Some(tab) = tabs.get_mut(s.as_str()) {
                tab.add_currency(&currency, n, cents)?;
            }
        }
        f.recorded = Some(true);
        for (_, currency, n, cents) in query::totals(&mut cx.tx, &f, Some(&open), None).await? {
            tabs.get_mut("released")
                .unwrap()
                .add_currency(&currency, n, cents)?;
            tabs.get_mut("open")
                .unwrap()
                .add_currency(&currency, -n, -cents)?;
        }
    }
    f.recorded = input.tab.map(|tab| tab == ListTab::InPayment);
    let mut total = Total::default();
    for (_, currency, n, cents) in
        query::totals(&mut cx.tx, &f, Some(&states), open_ids.as_deref()).await?
    {
        total.add_currency(&currency, n, cents)?;
    }
    let limit = input.limit.unwrap_or(100).clamp(1, 500);
    let mut page = query::page(
        &mut cx.tx,
        &f,
        Some(&states),
        open_ids.as_deref(),
        sort,
        after.as_ref(),
        limit as i64 + 1,
    )
    .await?;
    let next =
        if page.len() > limit {
            page.truncate(limit);
            Some(URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&page[limit - 1].position).map_err(anyhow::Error::from)?,
            ))
        } else {
            None
        };
    let total_by_currency = total.by_currency.clone();
    let tabs_by_currency: std::collections::HashMap<_, _> = tabs
        .iter()
        .map(|(k, v)| (*k, v.by_currency.clone()))
        .collect();
    let mut result = json!({"bills":list_rows(cx,&page,&mut evaluated.progress).await?,"total":total,"total_by_currency":total_by_currency,"next_cursor":next,"truncated":truncated});
    if input.counts {
        result["tabs"] = json!(tabs);
        result["tabs_by_currency"] = json!(tabs_by_currency);
    }
    Ok(result)
}
