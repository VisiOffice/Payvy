use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use store::bill_list::{self as query, Entry, Filter, Position, Sort};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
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
    /// With mine: also bills waiting on you that the approval rules keep
    /// you from approving (the inbox shows them as waiting on others).
    #[serde(skip)]
    include_blocked: bool,
}

const CEILING: usize = 5000;

#[derive(Default, Copy, Clone, Serialize)]
struct Total {
    count: i64,
    total_cents: i64,
}
impl Total {
    fn add(&mut self, count: i64, cents: i64) -> Result<(), CommandError> {
        self.count += count;
        self.total_cents = self.total_cents.checked_add(cents).ok_or_else(|| {
            CommandError::Invalid("list total exceeds integer cents range".into())
        })?;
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

fn group_by_bill<T>(rows: Vec<(Uuid, T)>) -> HashMap<Uuid, Vec<T>> {
    let mut by_bill = HashMap::new();
    for (id, row) in rows {
        by_bill.entry(id).or_insert_with(Vec::new).push(row);
    }
    by_bill
}

async fn matching_open(
    cx: &mut Cx<'_>,
    input: &List,
    candidates: Vec<Entry>,
    mut tabs: Option<&mut HashMap<&str, Total>>,
) -> Result<Vec<Entry>, CommandError> {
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
    let limits = store::auto_pay_limits(&mut cx.tx).await?;
    let duties = if input.mine && !input.include_blocked {
        Some(duties(cx, &ids).await?)
    } else {
        None
    };
    let mut matches = Vec::new();
    for r in candidates {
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
        let status = status_name(&p);
        let tab = match status {
            "awaiting_approval" => "awaiting_approval",
            "awaiting_release" | "ready_to_pay" => "ready_to_pay",
            "released" => "released",
            _ => "",
        };
        if let Some(tabs) = tabs.as_deref_mut().filter(|_| !tab.is_empty()) {
            tabs.entry(tab).or_default().add(1, r.payable)?;
        }
        if !permitted_status(input, status) {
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
                            .and_then(|d| turn(cx, d, b, wf, &p, approvals))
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
        matches.push(r);
    }
    Ok(matches)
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
    Ok(Filter {
        vendors,
        invoice: input.invoice_number.as_deref().map(rules::invoice_key),
        q: input
            .q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
        date_field,
        from: input.date_from,
        to: input.date_to,
        min: input.min_cents,
        max: input.max_cents,
        through: match after {
            Some(p) => p.through,
            None => query::list_time(&mut cx.tx).await?,
        },
        adjustments: store::disputed_payables(&mut cx.tx).await?,
    })
}

/// The inbox has no Load more control. Scan all open bills in received order,
/// evaluating and hydrating one page at a time in the same database snapshot.
pub(in crate::commands) async fn inbox_rows(cx: &mut Cx<'_>) -> Result<Vec<Value>, CommandError> {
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
        let mine = matching_open(cx, &input, candidates, None).await?;
        if !mine.is_empty() {
            rows.extend(list_rows(cx, &mine).await?);
        }
        if !more {
            return Ok(rows);
        }
    }
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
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
    let f = sql_filter(cx, &input, after.as_ref()).await?;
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
    if input.counts || (derived && permitted_state(&input, State::Open)) {
        let mut candidates = query::page(
            &mut cx.tx,
            &f,
            Some(&open),
            None,
            Sort::ReceivedDesc,
            None,
            (CEILING + 1) as i64,
        )
        .await?;
        truncated = candidates.len() > CEILING;
        candidates.truncate(CEILING);
        let matches =
            matching_open(cx, &input, candidates, input.counts.then_some(&mut tabs)).await?;
        if derived {
            open_ids = Some(matches.into_iter().map(|r| r.bill.id).collect::<Vec<_>>());
        }
    }
    let states: Vec<_> = [State::Open, State::Paid, State::Void, State::Rejected]
        .into_iter()
        .filter(|&s| {
            permitted_state(&input, s)
                && if s == State::Open {
                    derived || input.statuses.is_none()
                } else {
                    !input.mine && input.status.is_none() && permitted_status(&input, s.as_str())
                }
        })
        .map(|s| s.as_str().to_owned())
        .collect();
    let mut total = Total::default();
    for (_, n, cents) in query::totals(&mut cx.tx, &f, Some(&states), open_ids.as_deref()).await? {
        total.add(n, cents)?;
    }
    if input.counts {
        for (s, n, cents) in query::totals(&mut cx.tx, &f, None, None).await? {
            tabs.get_mut("all").unwrap().add(n, cents)?;
            if let Some(t) = tabs.get_mut(s.as_str()) {
                t.add(n, cents)?;
            }
        }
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
    let mut result = json!({"bills":list_rows(cx,&page).await?,"total":total,"next_cursor":next,"truncated":truncated});
    if input.counts {
        result["tabs"] = json!(tabs);
    }
    Ok(result)
}
