//! Workflow rules: company-wide CEL conditions over fixed additive actions.
//!
//! A rule can ONLY add requirements (`require_approval`, `wait_until`,
//! `pay_by`, `hold_for_person`, `no_transfer`, `flag`). No action weakens or
//! removes person sign-off, separation of duties, the auto-pay limit, PO
//! matching, funding, disputes, revisions, or the payment gate.
//!
//! CEL expressions are parsed, statically type-checked against the documented
//! fact schema, bounded by AST size/depth and comprehension iteration budgets,
//! and evaluated deterministically without I/O or a wall clock. Any evaluation
//! error (such as a missing date or an empty PO list) turns into
//! `hold_for_person("rule <name> could not be evaluated: …")`, so a broken
//! rule never lets a bill slip through.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use cel::common::ast::{
    CallExpr, ComprehensionExpr, EntryExpr, Expr, IdedExpr, ListExpr, LiteralValue, operators,
};
use cel::common::types::{
    CelDouble, CelDuration, CelInt, CelTimestamp, DOUBLE_TYPE, INT_TYPE, LIST_TYPE, TIMESTAMP_TYPE,
};
use cel::common::value::{CowVal, Val};
use cel::objects::{Key, Map};
use cel::parser::{Macro, MacroExprHelper};
use cel::{Context, Env, ExecutionError, ParseError, Program, RuntimeOptions, Value};
use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, TimeZone, Weekday};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;

/// Maximum number of rules in a single rule set version.
pub const MAX_RULES_PER_SET: usize = 50;
/// Maximum number of actions on a single rule.
pub const MAX_ACTIONS_PER_RULE: usize = 10;
/// Maximum UTF-8 byte length of a single CEL expression.
pub const MAX_EXPR_BYTES: usize = 2_000;
/// Maximum number of AST nodes in a single compiled CEL expression.
pub const MAX_AST_NODES: usize = 256;
/// Maximum nesting depth of a single compiled CEL expression.
pub const MAX_AST_DEPTH: usize = 32;
/// Maximum comprehension iterations per CEL evaluation.
pub const MAX_ITERATIONS: u64 = 1_000;
/// Maximum lookback window in days for `vendor_paid_within(days)`.
pub const MAX_PAID_WITHIN_DAYS: i64 = 366;
/// Maximum number of days accepted by `days(n)` and `business_days_before(date, n)`.
pub const MAX_HELPER_DAYS: i64 = 3_650;
/// Maximum rule name length in characters.
pub const MAX_RULE_NAME_LEN: usize = 80;
/// Maximum human description length in characters.
pub const MAX_RULE_DESC_LEN: usize = 500;
/// Maximum action reason length in characters.
pub const MAX_REASON_LEN: usize = 300;
/// Maximum `count` on `require_approval(role: ..., count: n)`.
pub const MAX_APPROVAL_COUNT: u32 = 10;

// ── Rule Set Data Model ──────────────────────────────────────────────────────

/// A company-wide versioned set of workflow rules.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleSet {
    pub rules: Vec<Rule>,
}

/// One workflow rule: a boolean CEL condition and one or more additive actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub name: String,
    pub description: String,
    /// CEL expression that must type-check to `bool`.
    pub when: String,
    /// One or more additive actions triggered when `when` evaluates to `true`.
    pub then: Vec<Action>,
}

/// Fixed additive action vocabulary. By construction there is no "allow",
/// "skip", or "bypass" action: a rule can only add requirements or notices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// An extra approval duty: either a specific actor (`person`) or `count`
    /// distinct people holding `role` (`"approver"` or `"admin"`).
    RequireApproval {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        person: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count: Option<u32>,
    },
    /// Not payable before this company date (`Cx::today`). `date` is a CEL
    /// expression returning a date (timestamp).
    WaitUntil { date: String },
    /// Shown as due, and a Waiting on you notice if not released by then;
    /// never pays anything by itself. `date` is a CEL expression returning a date.
    PayBy { date: String },
    /// Never auto-pays; the auto pay step evaluates to `awaiting_release` with
    /// this reason.
    HoldForPerson { reason: String },
    /// Release sends no bank transfer; the bill is paid elsewhere and a person
    /// marks it paid.
    NoTransfer { reason: String },
    /// Informational flag shown on the bill; blocks nothing.
    Flag { reason: String },
}

impl Action {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Action::RequireApproval { .. } => "require_approval",
            Action::WaitUntil { .. } => "wait_until",
            Action::PayBy { .. } => "pay_by",
            Action::HoldForPerson { .. } => "hold_for_person",
            Action::NoTransfer { .. } => "no_transfer",
            Action::Flag { .. } => "flag",
        }
    }
}

/// Which rule and action caused a derived workflow status or step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleCause {
    pub rule: String,
    pub action: String,
}

// ── Facts Handed to CEL ──────────────────────────────────────────────────────

/// PO funding state exposed to CEL as `"full"`, `"held"`, `"partial"`, `"none"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoFundingLevel {
    Full,
    Held,
    Partial,
    None,
}

impl PoFundingLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Held => "held",
            Self::Partial => "partial",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "full" => Self::Full,
            "held" => Self::Held,
            "partial" => Self::Partial,
            _ => Self::None,
        }
    }
}

/// Read-only bill facts for CEL evaluation. Never includes custom fields or
/// free text from the invoice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillFact {
    pub payable: Cents,
    pub currency: String,
    pub invoice_date: NaiveDate,
    pub due_date: Option<NaiveDate>,
    pub entered_by: String,
    pub line_count: usize,
}

/// Read-only vendor facts for CEL evaluation. Never includes custom fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorFact {
    pub id: Uuid,
    pub name: String,
    pub groups: Vec<String>,
    pub terms_days: i32,
    pub payments_count: i64,
    pub payee_age_days: i64,
}

/// Read-only PO fact for CEL evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoFact {
    pub number: String,
    pub period_start: Option<NaiveDate>,
    pub period_end: Option<NaiveDate>,
    pub funding: PoFundingLevel,
}

/// One historical payment to this vendor, used by `vendor_paid_within(days)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorPaymentFact {
    pub paid_on: NaiveDate,
    pub amount_cents: Cents,
    pub currency: String,
}

/// Complete read-only fact set handed to CEL. No clock other than `today`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleFacts {
    pub bill: BillFact,
    pub vendor: VendorFact,
    pub pos: Vec<PoFact>,
    pub today: NaiveDate,
    pub vendor_recent_payments: Vec<VendorPaymentFact>,
}

// ── Evaluated Effects ────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuleApprovalKind {
    Person { actor: String },
    Role { role: String, count: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleApproval {
    pub rule: String,
    pub step_id: String,
    #[serde(flatten)]
    pub kind: RuleApprovalKind,
    /// Actors eligible when restricted by role (e.g. `role: "admin"`).
    /// Empty for `role: "approver"` (any eligible approver) and for `person`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub role_actors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleWait {
    pub rule: String,
    pub step_id: String,
    pub until: NaiveDate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulePayBy {
    pub rule: String,
    pub date: NaiveDate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleHold {
    pub rule: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleNoTransfer {
    pub rule: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleFlag {
    pub rule: String,
    pub reason: String,
}

/// The additive requirements and notices produced by evaluating a rule set
/// against one bill's facts. Handed into `workflow::evaluate`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleEffects {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<RuleApproval>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<RuleWait>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pay_by: Vec<RulePayBy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holds: Vec<RuleHold>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_transfers: Vec<RuleNoTransfer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<RuleFlag>,
}

impl RuleEffects {
    pub fn is_empty(&self) -> bool {
        self.approvals.is_empty()
            && self.waits.is_empty()
            && self.pay_by.is_empty()
            && self.holds.is_empty()
            && self.no_transfers.is_empty()
            && self.flags.is_empty()
    }

    /// Earliest `pay_by` target date across all matched rules, if any.
    pub fn earliest_pay_by(&self) -> Option<&RulePayBy> {
        self.pay_by.iter().min_by_key(|p| p.date)
    }

    /// Latest `wait_until` date that is still in the future for `today`.
    pub fn active_wait(&self, today: NaiveDate) -> Option<&RuleWait> {
        self.waits
            .iter()
            .filter(|w| today < w.until)
            .max_by_key(|w| w.until)
    }

    /// Populates `role_actors` for role-restricted approvals (e.g. `role: "admin"`).
    pub fn populate_role_actors(&mut self, admin_actors: &[String]) {
        for ra in &mut self.approvals {
            if let RuleApprovalKind::Role { role, .. } = &ra.kind
                && role == "admin"
            {
                ra.role_actors = admin_actors.to_vec();
            }
        }
    }
}

/// Stable step_id slug for a rule name.
pub fn rule_slug(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_sep = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep && !slug.is_empty() {
            slug.push('_');
            prev_sep = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("rule");
    }
    slug
}

/// Stable `bill_approvals.step_id` for a rule's `require_approval` action.
pub fn rule_approval_step_id(rule_name: &str, approval_ordinal: usize) -> String {
    let slug = rule_slug(rule_name);
    if approval_ordinal == 0 {
        format!("rule:{slug}")
    } else {
        format!("rule:{slug}:{}", approval_ordinal + 1)
    }
}

/// Stable `step_id` for a rule's `wait_until` action.
pub fn rule_wait_step_id(rule_name: &str, wait_ordinal: usize) -> String {
    let slug = rule_slug(rule_name);
    if wait_ordinal == 0 {
        format!("rule_wait:{slug}")
    } else {
        format!("rule_wait:{slug}:{}", wait_ordinal + 1)
    }
}

// ── Pure Date / Money Helpers ────────────────────────────────────────────────

/// Steps backward `n` business days (Monday–Friday, no holidays) from `date`.
pub fn business_days_before(date: NaiveDate, n: i64) -> Result<NaiveDate, String> {
    if !(0..=MAX_HELPER_DAYS).contains(&n) {
        return Err(format!(
            "business_days_before days must be 0 to {MAX_HELPER_DAYS}, got {n}"
        ));
    }
    let mut current = date;
    let mut remaining = n;
    while remaining > 0 {
        current = current
            .pred_opt()
            .ok_or_else(|| "date underflow in business_days_before".to_owned())?;
        if !matches!(current.weekday(), Weekday::Sat | Weekday::Sun) {
            remaining -= 1;
        }
    }
    Ok(current)
}

fn date_to_cel_ts(d: NaiveDate) -> DateTime<FixedOffset> {
    let offset = FixedOffset::east_opt(0).expect("UTC offset");
    offset.from_utc_datetime(&d.and_hms_opt(0, 0, 0).expect("midnight"))
}

fn cel_ts_to_date(ts: DateTime<FixedOffset>) -> NaiveDate {
    ts.naive_utc().date()
}

/// Converts a dollar amount (integer) into integer cents.
pub fn usd_int(dollars: i64) -> Result<Cents, String> {
    dollars
        .checked_mul(100)
        .ok_or_else(|| format!("usd({dollars}) overflows cents"))
}

/// Converts a dollar amount (floating-point) into integer cents.
pub fn usd_double(dollars: f64) -> Result<Cents, String> {
    if !dollars.is_finite() {
        return Err("usd() requires a finite number".into());
    }
    let cents = (dollars * 100.0).round();
    if cents < i64::MIN as f64 || cents > i64::MAX as f64 {
        return Err(format!("usd({dollars}) overflows cents"));
    }
    Ok(cents as i64)
}

/// Sum of payments made to this vendor in `currency` strictly within the last
/// `days` calendar days up to and including `today` (`today - days < paid_on <= today`).
pub fn vendor_paid_within(
    payments: &[VendorPaymentFact],
    today: NaiveDate,
    currency: &str,
    days: i64,
) -> Result<Cents, String> {
    if !(0..=MAX_PAID_WITHIN_DAYS).contains(&days) {
        return Err(format!(
            "vendor_paid_within days must be 0 to {MAX_PAID_WITHIN_DAYS}, got {days}"
        ));
    }
    if days == 0 {
        return Ok(0);
    }
    let cutoff = today - Duration::days(days);
    let mut total: Cents = 0;
    for p in payments {
        if p.currency == currency && p.paid_on > cutoff && p.paid_on <= today {
            total = total
                .checked_add(p.amount_cents)
                .ok_or_else(|| "vendor_paid_within total overflows cents".to_owned())?;
        }
    }
    Ok(total)
}

// ── CEL Environment ──────────────────────────────────────────────────────────

fn rule_env() -> &'static Arc<Env> {
    static ENV: LazyLock<Arc<Env>> = LazyLock::new(|| {
        let mut env = Env::stdlib();
        env.set_options(RuntimeOptions::default().with_max_iterations(MAX_ITERATIONS));

        // days(n) -> duration
        env.add_overload("days", "days_int", vec![INT_TYPE], |args| {
            let n = *args[0]
                .downcast_ref::<CelInt>()
                .ok_or_else(|| ExecutionError::function_error("days", "expected integer"))?
                .inner();
            if !(-MAX_HELPER_DAYS..=MAX_HELPER_DAYS).contains(&n) {
                return Err(ExecutionError::function_error(
                    "days",
                    format!("days must be between -{MAX_HELPER_DAYS} and {MAX_HELPER_DAYS}"),
                ));
            }
            Ok(CowVal::owned(CelDuration::from(Duration::days(n))))
        })
        .expect("register days");

        // usd(dollars) -> int cents
        env.add_overload("usd", "usd_int", vec![INT_TYPE], |args| {
            let d = *args[0]
                .downcast_ref::<CelInt>()
                .ok_or_else(|| ExecutionError::function_error("usd", "expected number"))?
                .inner();
            let cents = usd_int(d).map_err(|e| ExecutionError::function_error("usd", e))?;
            Ok(CowVal::owned(CelInt::from(cents)))
        })
        .expect("register usd(int)");

        env.add_overload("usd", "usd_double", vec![DOUBLE_TYPE], |args| {
            let d = *args[0]
                .downcast_ref::<CelDouble>()
                .ok_or_else(|| ExecutionError::function_error("usd", "expected number"))?
                .inner();
            let cents = usd_double(d).map_err(|e| ExecutionError::function_error("usd", e))?;
            Ok(CowVal::owned(CelInt::from(cents)))
        })
        .expect("register usd(double)");

        // business_days_before(date, n) -> timestamp
        env.add_overload(
            "business_days_before",
            "business_days_before_ts_int",
            vec![TIMESTAMP_TYPE, INT_TYPE],
            |args| {
                let ts = *args[0]
                    .downcast_ref::<CelTimestamp>()
                    .ok_or_else(|| {
                        ExecutionError::function_error("business_days_before", "expected date")
                    })?
                    .inner();
                let n = *args[1]
                    .downcast_ref::<CelInt>()
                    .ok_or_else(|| {
                        ExecutionError::function_error("business_days_before", "expected integer")
                    })?
                    .inner();
                let result = business_days_before(cel_ts_to_date(ts), n)
                    .map_err(|e| ExecutionError::function_error("business_days_before", e))?;
                Ok(CowVal::owned(CelTimestamp::from(date_to_cel_ts(result))))
            },
        )
        .expect("register business_days_before");

        // math.least / math.greatest supporting lists or pairs of ints, doubles, or dates.
        register_math_extremes(&mut env);

        Arc::new(env)
    });
    &ENV
}

/// Plain parser environment without macro expansion, used for mechanical
/// plain-English rendering so `pos.exists(...)`, `pos.map(...)`, `math.least(...)`
/// keep their readable surface forms.
fn render_env() -> &'static Env {
    static ENV: LazyLock<Env> = LazyLock::new(Env::default);
    &ENV
}

fn register_math_extremes(env: &mut Env) {
    let overloads: [(&str, cel::common::functions::Function); 2] =
        [("math.@min", math_min), ("math.@max", math_max)];
    for (name, func) in overloads {
        env.add_overload(name, &format!("{name}(list)"), vec![LIST_TYPE], func)
            .expect("register math list overload");
        for (tag, ty) in [
            ("int", INT_TYPE),
            ("double", DOUBLE_TYPE),
            ("timestamp", TIMESTAMP_TYPE),
        ] {
            env.add_overload(
                name,
                &format!("{name}({tag},{tag})"),
                vec![ty.to_owned(), ty],
                func,
            )
            .expect("register math pair overload");
        }
    }
    env.add_macro(Macro::receiver_var_arg("least", |helper, target, args| {
        expand_math_macro(helper, target, args, "least", "math.@min")
    }))
    .expect("register math.least macro");
    env.add_macro(Macro::receiver_var_arg(
        "greatest",
        |helper, target, args| expand_math_macro(helper, target, args, "greatest", "math.@max"),
    ))
    .expect("register math.greatest macro");
}

fn expand_math_macro(
    helper: &mut MacroExprHelper<'_>,
    target: &mut Option<IdedExpr>,
    args: &mut Vec<IdedExpr>,
    macro_name: &str,
    function: &str,
) -> Result<Option<IdedExpr>, ParseError> {
    let Some(t) = target
        .as_ref()
        .filter(|t| matches!(&t.expr, Expr::Ident(ns) if ns == "math"))
    else {
        return Ok(None);
    };
    if args.is_empty() {
        return Err(helper.new_error(
            t.id,
            format!("math.{macro_name}() requires at least one argument"),
        ));
    }
    let mut args = std::mem::take(args);
    if args.len() > 2 {
        args = vec![helper.next_expr(Expr::List(ListExpr::new(args)))];
    }
    Ok(Some(helper.next_expr(Expr::Call(CallExpr {
        func_name: function.to_owned(),
        target: None,
        args,
    }))))
}

fn math_min<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    math_extreme("math.least", Ordering::Less, args)
}

fn math_max<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    math_extreme("math.greatest", Ordering::Greater, args)
}

fn compare_extreme(function: &str, a: &dyn Val, b: &dyn Val) -> Result<Ordering, ExecutionError> {
    if let (Some(x), Some(y)) = (a.downcast_ref::<CelInt>(), b.downcast_ref::<CelInt>()) {
        return Ok(x.inner().cmp(y.inner()));
    }
    if let (Some(x), Some(y)) = (a.downcast_ref::<CelDouble>(), b.downcast_ref::<CelDouble>()) {
        return x
            .inner()
            .partial_cmp(y.inner())
            .ok_or_else(|| ExecutionError::function_error(function, "cannot compare NaN values"));
    }
    if let (Some(x), Some(y)) = (
        a.downcast_ref::<CelTimestamp>(),
        b.downcast_ref::<CelTimestamp>(),
    ) {
        return Ok(x.inner().cmp(y.inner()));
    }
    Err(ExecutionError::function_error(
        function,
        format!(
            "elements must be non-null numbers or dates of the same type (got {} and {})",
            a.get_type().name(),
            b.get_type().name()
        ),
    ))
}

fn check_extreme_item(function: &str, item: &dyn Val) -> Result<(), ExecutionError> {
    if item.downcast_ref::<CelInt>().is_some()
        || item.downcast_ref::<CelDouble>().is_some()
        || item.downcast_ref::<CelTimestamp>().is_some()
    {
        Ok(())
    } else {
        Err(ExecutionError::function_error(
            function,
            format!(
                "missing or unsupported element of type {}",
                item.get_type().name()
            ),
        ))
    }
}

fn math_extreme<'b, 'v>(
    function: &str,
    wanted: Ordering,
    mut args: Vec<CowVal<'b, 'v>>,
) -> Result<CowVal<'b, 'v>, ExecutionError> {
    match (args.pop(), args.pop()) {
        (Some(second), Some(first)) => {
            if compare_extreme(function, first.as_ref(), second.as_ref())? == wanted.reverse() {
                Ok(second)
            } else {
                Ok(first)
            }
        }
        (Some(arg), None) => {
            let Some(list) = arg.as_ref().as_iterable() else {
                check_extreme_item(function, arg.as_ref())?;
                return Ok(arg);
            };
            let mut iter = list.iter();
            let mut best = iter
                .next()
                .ok_or_else(|| ExecutionError::function_error(function, "the list is empty"))?;
            check_extreme_item(function, best)?;
            while let Some(item) = iter.next() {
                check_extreme_item(function, item)?;
                if compare_extreme(function, best, item)? == wanted.reverse() {
                    best = item;
                }
            }
            Ok(CowVal::Owned(best.clone_as_boxed()))
        }
        _ => Err(ExecutionError::invalid_argument_count(1, 0)),
    }
}

// ── Static Type Checking & Budget Validation ─────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum SchemaType {
    Bool,
    Int,
    Double,
    String,
    Timestamp,
    Duration,
    Bill,
    Vendor,
    Po,
    List(Box<SchemaType>),
    Null,
    Unknown,
}

impl SchemaType {
    fn label(&self) -> String {
        match self {
            Self::Bool => "bool".into(),
            Self::Int => "int".into(),
            Self::Double => "double".into(),
            Self::String => "string".into(),
            Self::Timestamp => "date".into(),
            Self::Duration => "duration".into(),
            Self::Bill => "bill".into(),
            Self::Vendor => "vendor".into(),
            Self::Po => "po".into(),
            Self::List(inner) => format!("list<{}>", inner.label()),
            Self::Null => "null".into(),
            Self::Unknown => "unknown".into(),
        }
    }

    fn is_number(&self) -> bool {
        matches!(self, Self::Int | Self::Double)
    }

    fn compatible_with(&self, other: &Self) -> bool {
        if self == other || matches!(self, Self::Unknown) || matches!(other, Self::Unknown) {
            return true;
        }
        if matches!(self, Self::Null) || matches!(other, Self::Null) {
            return true;
        }
        if self.is_number() && other.is_number() {
            return true;
        }
        if let (Self::List(a), Self::List(b)) = (self, other) {
            return a.compatible_with(b);
        }
        false
    }
}

fn check_budget(expr: &IdedExpr) -> Result<(), String> {
    fn walk(expr: &IdedExpr, depth: usize, nodes: &mut usize) -> Result<(), String> {
        if depth > MAX_AST_DEPTH {
            return Err(format!(
                "expression nesting exceeds maximum depth of {MAX_AST_DEPTH}"
            ));
        }
        *nodes += 1;
        if *nodes > MAX_AST_NODES {
            return Err(format!(
                "expression exceeds maximum size of {MAX_AST_NODES} AST nodes"
            ));
        }
        match &expr.expr {
            Expr::Unspecified | Expr::Ident(_) | Expr::Literal(_) => {}
            Expr::Select(sel) => walk(&sel.operand, depth + 1, nodes)?,
            Expr::Call(call) => {
                if let Some(target) = &call.target {
                    walk(target, depth + 1, nodes)?;
                }
                for arg in &call.args {
                    walk(arg, depth + 1, nodes)?;
                }
            }
            Expr::List(list) => {
                for el in &list.elements {
                    walk(el, depth + 1, nodes)?;
                }
            }
            Expr::Map(map) => {
                for entry in &map.entries {
                    if let EntryExpr::MapEntry(e) = &entry.expr {
                        walk(&e.key, depth + 1, nodes)?;
                        walk(&e.value, depth + 1, nodes)?;
                    }
                }
            }
            Expr::Struct(st) => {
                for entry in &st.entries {
                    if let EntryExpr::StructField(f) = &entry.expr {
                        walk(&f.value, depth + 1, nodes)?;
                    }
                }
            }
            Expr::Comprehension(c) => {
                walk(&c.iter_range, depth + 1, nodes)?;
                walk(&c.accu_init, depth + 1, nodes)?;
                walk(&c.loop_cond, depth + 1, nodes)?;
                walk(&c.loop_step, depth + 1, nodes)?;
                walk(&c.result, depth + 1, nodes)?;
            }
        }
        Ok(())
    }
    let mut nodes = 0;
    walk(expr, 1, &mut nodes)
}

fn type_check(expr: &IdedExpr, scope: &HashMap<String, SchemaType>) -> Result<SchemaType, String> {
    match &expr.expr {
        Expr::Unspecified => Err("empty expression".into()),
        Expr::Literal(lit) => Ok(match lit {
            LiteralValue::Boolean(_) => SchemaType::Bool,
            LiteralValue::Int(_) | LiteralValue::UInt(_) => SchemaType::Int,
            LiteralValue::Double(_) => SchemaType::Double,
            LiteralValue::String(_) => SchemaType::String,
            LiteralValue::Null => SchemaType::Null,
            LiteralValue::Bytes(_) => {
                return Err("bytes literals are not supported in rules".into());
            }
        }),
        Expr::Ident(name) => {
            if let Some(ty) = scope.get(name) {
                return Ok(ty.clone());
            }
            match name.as_str() {
                "bill" => Ok(SchemaType::Bill),
                "vendor" => Ok(SchemaType::Vendor),
                "pos" => Ok(SchemaType::List(Box::new(SchemaType::Po))),
                "today" => Ok(SchemaType::Timestamp),
                other => Err(format!(
                    "unknown identifier {other:?}; allowed top-level facts are bill, vendor, pos, today"
                )),
            }
        }
        Expr::Select(sel) => {
            let parent = type_check(&sel.operand, scope)?;
            let field_ty = match (&parent, sel.field.as_str()) {
                (SchemaType::Bill, "payable") => SchemaType::Int,
                (SchemaType::Bill, "currency") => SchemaType::String,
                (SchemaType::Bill, "invoice_date") => SchemaType::Timestamp,
                (SchemaType::Bill, "due_date") => SchemaType::Timestamp,
                (SchemaType::Bill, "entered_by") => SchemaType::String,
                (SchemaType::Bill, "line_count") => SchemaType::Int,
                (SchemaType::Vendor, "id") => SchemaType::String,
                (SchemaType::Vendor, "name") => SchemaType::String,
                (SchemaType::Vendor, "groups") => SchemaType::List(Box::new(SchemaType::String)),
                (SchemaType::Vendor, "terms_days") => SchemaType::Int,
                (SchemaType::Vendor, "payments_count") => SchemaType::Int,
                (SchemaType::Vendor, "payee_age_days") => SchemaType::Int,
                (SchemaType::Po, "number") => SchemaType::String,
                (SchemaType::Po, "period_start") => SchemaType::Timestamp,
                (SchemaType::Po, "period_end") => SchemaType::Timestamp,
                (SchemaType::Po, "funding") => SchemaType::String,
                _ => {
                    return Err(format!(
                        "{} has no field {:?} in the rule fact schema",
                        parent.label(),
                        sel.field
                    ));
                }
            };
            if sel.test {
                Ok(SchemaType::Bool)
            } else {
                Ok(field_ty)
            }
        }
        Expr::List(list) => {
            let mut elem_ty = SchemaType::Unknown;
            for el in &list.elements {
                let ty = type_check(el, scope)?;
                if elem_ty == SchemaType::Unknown {
                    elem_ty = ty;
                } else if !elem_ty.compatible_with(&ty) {
                    return Err(format!(
                        "list mixes incompatible types {} and {}",
                        elem_ty.label(),
                        ty.label()
                    ));
                }
            }
            Ok(SchemaType::List(Box::new(elem_ty)))
        }
        Expr::Map(_) | Expr::Struct(_) => {
            Err("map and struct literals are not supported in workflow rules".into())
        }
        Expr::Comprehension(c) => type_check_comprehension(c, scope),
        Expr::Call(call) => type_check_call(call, scope),
    }
}

fn type_check_comprehension(
    c: &ComprehensionExpr,
    scope: &HashMap<String, SchemaType>,
) -> Result<SchemaType, String> {
    let range_ty = type_check(&c.iter_range, scope)?;
    let elem_ty = match range_ty {
        SchemaType::List(inner) => *inner,
        other => {
            return Err(format!(
                "comprehension target must be a list, got {}",
                other.label()
            ));
        }
    };
    let accu_ty = type_check(&c.accu_init, scope)?;
    let mut inner_scope = scope.clone();
    inner_scope.insert(c.iter_var.clone(), elem_ty);
    inner_scope.insert(c.accu_var.clone(), accu_ty.clone());

    let cond_ty = type_check(&c.loop_cond, &inner_scope)?;
    if cond_ty != SchemaType::Bool {
        return Err(format!(
            "comprehension condition must be bool, got {}",
            cond_ty.label()
        ));
    }
    let step_ty = type_check(&c.loop_step, &inner_scope)?;
    // `map` starts with `[]` (`List(Unknown)`) and appends `[expr]`, refining the accumulator type.
    let final_accu_ty = match (&accu_ty, &step_ty) {
        (SchemaType::List(a), SchemaType::List(b)) if **a == SchemaType::Unknown => {
            SchemaType::List(b.clone())
        }
        _ if accu_ty.compatible_with(&step_ty) => step_ty,
        _ => {
            return Err(format!(
                "comprehension step type {} doesn't match accumulator {}",
                step_ty.label(),
                accu_ty.label()
            ));
        }
    };
    let mut res_scope = scope.clone();
    res_scope.insert(c.accu_var.clone(), final_accu_ty);
    type_check(&c.result, &res_scope)
}

fn type_check_call(
    call: &CallExpr,
    scope: &HashMap<String, SchemaType>,
) -> Result<SchemaType, String> {
    if let Some(target) = &call.target {
        let recv = type_check(target, scope)?;
        let arg_tys: Vec<SchemaType> = call
            .args
            .iter()
            .map(|a| type_check(a, scope))
            .collect::<Result<_, _>>()?;
        return match (call.func_name.as_str(), &recv, arg_tys.as_slice()) {
            ("startsWith" | "endsWith" | "contains", SchemaType::String, [SchemaType::String]) => {
                Ok(SchemaType::Bool)
            }
            ("size", SchemaType::List(_) | SchemaType::String, []) => Ok(SchemaType::Int),
            _ => Err(format!(
                "method {:?} is not supported on {} with those arguments",
                call.func_name,
                recv.label()
            )),
        };
    }

    let arg_tys: Vec<SchemaType> = call
        .args
        .iter()
        .map(|a| type_check(a, scope))
        .collect::<Result<_, _>>()?;

    match (call.func_name.as_str(), arg_tys.as_slice()) {
        (operators::LOGICAL_AND | operators::LOGICAL_OR, [SchemaType::Bool, SchemaType::Bool]) => {
            Ok(SchemaType::Bool)
        }
        (operators::LOGICAL_NOT | operators::NOT_STRICTLY_FALSE, [SchemaType::Bool]) => {
            Ok(SchemaType::Bool)
        }
        (operators::NEGATE, [t]) if t.is_number() => Ok(t.clone()),
        (operators::CONDITIONAL, [SchemaType::Bool, a, b]) if a.compatible_with(b) => {
            Ok(if *a == SchemaType::Unknown {
                b.clone()
            } else {
                a.clone()
            })
        }
        (operators::EQUALS | operators::NOT_EQUALS, [a, b]) if a.compatible_with(b) => {
            Ok(SchemaType::Bool)
        }
        (
            operators::LESS
            | operators::LESS_EQUALS
            | operators::GREATER
            | operators::GREATER_EQUALS,
            [a, b],
        ) => match (a, b) {
            (x, y) if x.is_number() && y.is_number() => Ok(SchemaType::Bool),
            (SchemaType::Timestamp, SchemaType::Timestamp)
            | (SchemaType::Duration, SchemaType::Duration)
            | (SchemaType::String, SchemaType::String) => Ok(SchemaType::Bool),
            _ => Err(format!("cannot compare {} with {}", a.label(), b.label())),
        },
        (operators::IN, [elem, SchemaType::List(item)]) if elem.compatible_with(item) => {
            Ok(SchemaType::Bool)
        }
        (operators::ADD, [a, b]) => match (a, b) {
            (SchemaType::Int, SchemaType::Int) => Ok(SchemaType::Int),
            (SchemaType::Double, SchemaType::Double) => Ok(SchemaType::Double),
            (SchemaType::Timestamp, SchemaType::Duration)
            | (SchemaType::Duration, SchemaType::Timestamp) => Ok(SchemaType::Timestamp),
            (SchemaType::Duration, SchemaType::Duration) => Ok(SchemaType::Duration),
            (SchemaType::String, SchemaType::String) => Ok(SchemaType::String),
            (SchemaType::List(x), SchemaType::List(y)) if x.compatible_with(y) => {
                let elem = if **x == SchemaType::Unknown {
                    y.clone()
                } else {
                    x.clone()
                };
                Ok(SchemaType::List(elem))
            }
            _ => Err(format!("cannot add {} and {}", a.label(), b.label())),
        },
        (operators::SUBSTRACT, [a, b]) => match (a, b) {
            (SchemaType::Int, SchemaType::Int) => Ok(SchemaType::Int),
            (SchemaType::Double, SchemaType::Double) => Ok(SchemaType::Double),
            (SchemaType::Timestamp, SchemaType::Duration) => Ok(SchemaType::Timestamp),
            (SchemaType::Timestamp, SchemaType::Timestamp) => Ok(SchemaType::Duration),
            (SchemaType::Duration, SchemaType::Duration) => Ok(SchemaType::Duration),
            _ => Err(format!("cannot subtract {} from {}", b.label(), a.label())),
        },
        (operators::MULTIPLY | operators::DIVIDE | operators::MODULO, [a, b]) => match (a, b) {
            (SchemaType::Int, SchemaType::Int) => Ok(SchemaType::Int),
            (SchemaType::Double, SchemaType::Double) if call.func_name != operators::MODULO => {
                Ok(SchemaType::Double)
            }
            _ => Err(format!(
                "arithmetic operator {} requires matching numbers, got {} and {}",
                call.func_name,
                a.label(),
                b.label()
            )),
        },
        (operators::INDEX, [SchemaType::List(inner), SchemaType::Int]) => Ok((**inner).clone()),
        ("size", [SchemaType::List(_) | SchemaType::String]) => Ok(SchemaType::Int),
        ("days", [SchemaType::Int]) => Ok(SchemaType::Duration),
        ("usd", [t]) if t.is_number() => Ok(SchemaType::Int),
        ("business_days_before", [SchemaType::Timestamp, SchemaType::Int]) => {
            Ok(SchemaType::Timestamp)
        }
        ("vendor_paid_within", [SchemaType::Int]) => {
            if let Some(Expr::Literal(LiteralValue::Int(n))) = call.args.first().map(|a| &a.expr)
                && !(1..=MAX_PAID_WITHIN_DAYS).contains(n.inner())
            {
                return Err(format!(
                    "vendor_paid_within(days) must be 1 to {MAX_PAID_WITHIN_DAYS}"
                ));
            }
            Ok(SchemaType::Int)
        }
        ("math.@min" | "math.@max", [SchemaType::List(inner)]) => match inner.as_ref() {
            SchemaType::Int | SchemaType::Double | SchemaType::Timestamp => Ok((**inner).clone()),
            other => Err(format!(
                "math.least/math.greatest list elements must be int, double, or date; got {}",
                other.label()
            )),
        },
        ("math.@min" | "math.@max", [a, b])
            if a == b
                && matches!(
                    a,
                    SchemaType::Int | SchemaType::Double | SchemaType::Timestamp
                ) =>
        {
            Ok(a.clone())
        }
        (name, _) => Err(format!(
            "unsupported function or invalid argument types for {name:?}"
        )),
    }
}

fn compile_checked(source: &str, expected: SchemaType) -> Result<Program, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("CEL expression cannot be empty".into());
    }
    if trimmed.len() > MAX_EXPR_BYTES {
        return Err(format!(
            "CEL expression exceeds maximum length of {MAX_EXPR_BYTES} bytes"
        ));
    }
    let program = rule_env()
        .compile(trimmed)
        .map_err(|e| format!("CEL syntax error: {e}"))?;
    check_budget(program.expression())?;
    let actual = type_check(program.expression(), &HashMap::new())?;
    if actual != expected {
        return Err(format!(
            "expression evaluates to {}, expected {}",
            actual.label(),
            expected.label()
        ));
    }
    Ok(program)
}

/// Validates every rule in a rule set: names, descriptions, CEL syntax,
/// static schema types, budgets, and action arguments.
pub fn validate_rule_set(set: &RuleSet) -> Result<(), String> {
    if set.rules.len() > MAX_RULES_PER_SET {
        return Err(format!(
            "a rule set can have at most {MAX_RULES_PER_SET} rules"
        ));
    }
    let mut seen_slugs = HashSet::new();
    for (idx, rule) in set.rules.iter().enumerate() {
        let name = rule.name.trim();
        if name.is_empty() || name.chars().count() > MAX_RULE_NAME_LEN {
            return Err(format!(
                "rule #{}: name must be 1 to {MAX_RULE_NAME_LEN} characters",
                idx + 1
            ));
        }
        if name.chars().any(|c| c.is_control()) {
            return Err(format!(
                "rule {name:?}: name cannot contain control characters"
            ));
        }
        let slug = rule_slug(name);
        if !seen_slugs.insert(slug) {
            return Err(format!(
                "rule {name:?}: duplicate rule name (rules must have distinct names)"
            ));
        }
        let desc = rule.description.trim();
        if desc.is_empty() || desc.chars().count() > MAX_RULE_DESC_LEN {
            return Err(format!(
                "rule {name:?}: description must be 1 to {MAX_RULE_DESC_LEN} characters"
            ));
        }
        compile_checked(&rule.when, SchemaType::Bool)
            .map_err(|e| format!("rule {name:?} `when`: {e}"))?;
        if rule.then.is_empty() {
            return Err(format!(
                "rule {name:?}: must have at least one action in `then`"
            ));
        }
        if rule.then.len() > MAX_ACTIONS_PER_RULE {
            return Err(format!(
                "rule {name:?}: at most {MAX_ACTIONS_PER_RULE} actions per rule"
            ));
        }
        for (a_idx, action) in rule.then.iter().enumerate() {
            validate_action(name, a_idx, action)?;
        }
    }
    Ok(())
}

fn validate_action(rule_name: &str, idx: usize, action: &Action) -> Result<(), String> {
    match action {
        Action::RequireApproval {
            person,
            role,
            count,
        } => match (
            person.as_deref().map(str::trim),
            role.as_deref().map(str::trim),
        ) {
            (Some(actor), None) => {
                if actor.is_empty() || actor.len() > 80 {
                    return Err(format!(
                        "rule {rule_name:?} action #{}: person actor name cannot be empty",
                        idx + 1
                    ));
                }
                if count.is_some_and(|c| c != 1) {
                    return Err(format!(
                        "rule {rule_name:?} action #{}: count applies only to role approvals",
                        idx + 1
                    ));
                }
                Ok(())
            }
            (None, Some(role_name)) => {
                if !matches!(role_name, "approver" | "admin") {
                    return Err(format!(
                        "rule {rule_name:?} action #{}: role must be \"approver\" or \"admin\"",
                        idx + 1
                    ));
                }
                let n = count.unwrap_or(1);
                if !(1..=MAX_APPROVAL_COUNT).contains(&n) {
                    return Err(format!(
                        "rule {rule_name:?} action #{}: count must be 1 to {MAX_APPROVAL_COUNT}",
                        idx + 1
                    ));
                }
                Ok(())
            }
            _ => Err(format!(
                "rule {rule_name:?} action #{}: require_approval must specify either person or role (not both)",
                idx + 1
            )),
        },
        Action::WaitUntil { date } => {
            compile_checked(date, SchemaType::Timestamp)
                .map_err(|e| format!("rule {rule_name:?} `wait_until`: {e}"))?;
            Ok(())
        }
        Action::PayBy { date } => {
            compile_checked(date, SchemaType::Timestamp)
                .map_err(|e| format!("rule {rule_name:?} `pay_by`: {e}"))?;
            Ok(())
        }
        Action::HoldForPerson { reason }
        | Action::NoTransfer { reason }
        | Action::Flag { reason } => {
            let r = reason.trim();
            if r.is_empty() || r.chars().count() > MAX_REASON_LEN {
                return Err(format!(
                    "rule {rule_name:?} `{}`: reason must be 1 to {MAX_REASON_LEN} characters",
                    action.kind_name()
                ));
            }
            Ok(())
        }
    }
}

/// Returns all `person` actor names referenced by `require_approval` actions in
/// this rule set, paired with the rule name.
pub fn named_approvers(set: &RuleSet) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    for rule in &set.rules {
        for action in &rule.then {
            if let Action::RequireApproval {
                person: Some(actor),
                ..
            } = action
            {
                out.push((rule.name.as_str(), actor.trim()));
            }
        }
    }
    out
}

/// Returns whether any expression in the rule set calls `vendor_paid_within`.
pub fn uses_vendor_paid_within(set: &RuleSet) -> bool {
    set.rules.iter().any(|r| {
        r.when.contains("vendor_paid_within")
            || r.then.iter().any(|a| match a {
                Action::WaitUntil { date } | Action::PayBy { date } => {
                    date.contains("vendor_paid_within")
                }
                _ => false,
            })
    })
}

/// Returns all vendor group names explicitly referenced against `vendor.groups`
/// across `set` (in `when`, `wait_until`, and `pay_by` CEL expressions), paired
/// with the rule name and deduplicated preserving order.
pub fn referenced_vendor_groups(set: &RuleSet) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for rule in &set.rules {
        let mut exprs: Vec<&str> = vec![rule.when.as_str()];
        for action in &rule.then {
            if let Action::WaitUntil { date } | Action::PayBy { date } = action {
                exprs.push(date.as_str());
            }
        }
        let mut found = Vec::new();
        for src in exprs {
            if let Ok(program) = rule_env().compile(src.trim()) {
                collect_referenced_groups(
                    program.expression(),
                    &HashSet::new(),
                    &HashMap::new(),
                    &mut found,
                );
            }
        }
        for group in found {
            if seen.insert((rule.name.clone(), group.clone())) {
                out.push((rule.name.clone(), group));
            }
        }
    }
    out
}

fn is_vendor_groups_expr(expr: &IdedExpr) -> bool {
    match &expr.expr {
        Expr::Select(sel) => {
            !sel.test
                && sel.field == "groups"
                && matches!(&sel.operand.expr, Expr::Ident(name) if name == "vendor")
        }
        Expr::Call(call) if call.target.is_none() && call.func_name == operators::ADD => {
            call.args.iter().any(is_vendor_groups_expr)
        }
        _ => false,
    }
}

fn is_group_elem_expr(expr: &IdedExpr, group_elem_vars: &HashSet<String>) -> bool {
    match &expr.expr {
        Expr::Ident(name) => group_elem_vars.contains(name),
        Expr::Call(call) if call.target.is_none() && call.func_name == operators::INDEX => {
            call.args.first().is_some_and(is_vendor_groups_expr)
        }
        _ => false,
    }
}

fn extract_string_literals(
    expr: &IdedExpr,
    string_list_vars: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    match &expr.expr {
        Expr::Literal(LiteralValue::String(s)) => vec![s.inner().to_owned()],
        Expr::Ident(name) => string_list_vars.get(name).cloned().unwrap_or_default(),
        Expr::List(list) => list
            .elements
            .iter()
            .filter_map(|el| match &el.expr {
                Expr::Literal(LiteralValue::String(s)) => Some(s.inner().to_owned()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn collect_referenced_groups(
    expr: &IdedExpr,
    group_elem_vars: &HashSet<String>,
    string_list_vars: &HashMap<String, Vec<String>>,
    out: &mut Vec<String>,
) {
    match &expr.expr {
        Expr::Unspecified | Expr::Ident(_) | Expr::Literal(_) => {}
        Expr::Select(sel) => {
            collect_referenced_groups(&sel.operand, group_elem_vars, string_list_vars, out);
        }
        Expr::List(list) => {
            for el in &list.elements {
                collect_referenced_groups(el, group_elem_vars, string_list_vars, out);
            }
        }
        Expr::Map(map) => {
            for entry in &map.entries {
                if let EntryExpr::MapEntry(e) = &entry.expr {
                    collect_referenced_groups(&e.key, group_elem_vars, string_list_vars, out);
                    collect_referenced_groups(&e.value, group_elem_vars, string_list_vars, out);
                }
            }
        }
        Expr::Struct(st) => {
            for entry in &st.entries {
                if let EntryExpr::StructField(f) = &entry.expr {
                    collect_referenced_groups(&f.value, group_elem_vars, string_list_vars, out);
                }
            }
        }
        Expr::Call(call) => {
            if call.target.is_none() {
                match (call.func_name.as_str(), call.args.as_slice()) {
                    (operators::IN, [lhs, rhs]) => {
                        if is_vendor_groups_expr(rhs) {
                            out.extend(extract_string_literals(lhs, string_list_vars));
                        }
                        if is_group_elem_expr(lhs, group_elem_vars) {
                            out.extend(extract_string_literals(rhs, string_list_vars));
                        }
                    }
                    (operators::EQUALS | operators::NOT_EQUALS, [lhs, rhs]) => {
                        if is_group_elem_expr(lhs, group_elem_vars) || is_vendor_groups_expr(lhs) {
                            out.extend(extract_string_literals(rhs, string_list_vars));
                        }
                        if is_group_elem_expr(rhs, group_elem_vars) || is_vendor_groups_expr(rhs) {
                            out.extend(extract_string_literals(lhs, string_list_vars));
                        }
                    }
                    _ => {}
                }
            }
            if let Some(target) = &call.target {
                collect_referenced_groups(target, group_elem_vars, string_list_vars, out);
            }
            for arg in &call.args {
                collect_referenced_groups(arg, group_elem_vars, string_list_vars, out);
            }
        }
        Expr::Comprehension(c) => {
            collect_referenced_groups(&c.iter_range, group_elem_vars, string_list_vars, out);
            collect_referenced_groups(&c.accu_init, group_elem_vars, string_list_vars, out);

            let mut inner_elem_vars = group_elem_vars.clone();
            let mut inner_list_vars = string_list_vars.clone();
            inner_elem_vars.remove(&c.iter_var);
            inner_elem_vars.remove(&c.accu_var);
            inner_list_vars.remove(&c.iter_var);
            inner_list_vars.remove(&c.accu_var);

            if is_vendor_groups_expr(&c.iter_range) {
                inner_elem_vars.insert(c.iter_var.clone());
            } else if let Expr::List(_) = &c.iter_range.expr {
                let lits = extract_string_literals(&c.iter_range, string_list_vars);
                if !lits.is_empty() {
                    inner_list_vars.insert(c.iter_var.clone(), lits);
                }
            }

            collect_referenced_groups(&c.loop_cond, &inner_elem_vars, &inner_list_vars, out);
            collect_referenced_groups(&c.loop_step, &inner_elem_vars, &inner_list_vars, out);

            let mut res_elem_vars = group_elem_vars.clone();
            let mut res_list_vars = string_list_vars.clone();
            res_elem_vars.remove(&c.accu_var);
            res_list_vars.remove(&c.accu_var);
            collect_referenced_groups(&c.result, &res_elem_vars, &res_list_vars, out);
        }
    }
}

// ── Evaluation ───────────────────────────────────────────────────────────────

fn build_context<'a>(facts: &'a RuleFacts) -> Context<'a, 'a> {
    let mut ctx = Context::with_env(Arc::clone(rule_env()));

    // bill map
    let mut bill_map: HashMap<Key, Value> = HashMap::new();
    bill_map.insert(Key::from("payable"), Value::Int(facts.bill.payable));
    bill_map.insert(
        Key::from("currency"),
        Value::String(Arc::new(facts.bill.currency.clone())),
    );
    bill_map.insert(
        Key::from("invoice_date"),
        Value::Timestamp(date_to_cel_ts(facts.bill.invoice_date)),
    );
    bill_map.insert(
        Key::from("due_date"),
        match facts.bill.due_date {
            Some(d) => Value::Timestamp(date_to_cel_ts(d)),
            None => Value::Null,
        },
    );
    bill_map.insert(
        Key::from("entered_by"),
        Value::String(Arc::new(facts.bill.entered_by.clone())),
    );
    bill_map.insert(
        Key::from("line_count"),
        Value::Int(facts.bill.line_count as i64),
    );
    ctx.add_variable_from_value(
        "bill",
        Value::Map(Map {
            map: Arc::new(bill_map),
        }),
    );

    // vendor map
    let mut vendor_map: HashMap<Key, Value> = HashMap::new();
    vendor_map.insert(
        Key::from("id"),
        Value::String(Arc::new(facts.vendor.id.to_string())),
    );
    vendor_map.insert(
        Key::from("name"),
        Value::String(Arc::new(facts.vendor.name.clone())),
    );
    let groups: Vec<Value> = facts
        .vendor
        .groups
        .iter()
        .map(|g| Value::String(Arc::new(g.clone())))
        .collect();
    vendor_map.insert(Key::from("groups"), Value::List(Arc::new(groups)));
    vendor_map.insert(
        Key::from("terms_days"),
        Value::Int(i64::from(facts.vendor.terms_days)),
    );
    vendor_map.insert(
        Key::from("payments_count"),
        Value::Int(facts.vendor.payments_count),
    );
    vendor_map.insert(
        Key::from("payee_age_days"),
        Value::Int(facts.vendor.payee_age_days),
    );
    ctx.add_variable_from_value(
        "vendor",
        Value::Map(Map {
            map: Arc::new(vendor_map),
        }),
    );

    // pos list
    let pos: Vec<Value> = facts
        .pos
        .iter()
        .map(|p| {
            let mut m: HashMap<Key, Value> = HashMap::new();
            m.insert(
                Key::from("number"),
                Value::String(Arc::new(p.number.clone())),
            );
            m.insert(
                Key::from("period_start"),
                match p.period_start {
                    Some(d) => Value::Timestamp(date_to_cel_ts(d)),
                    None => Value::Null,
                },
            );
            m.insert(
                Key::from("period_end"),
                match p.period_end {
                    Some(d) => Value::Timestamp(date_to_cel_ts(d)),
                    None => Value::Null,
                },
            );
            m.insert(
                Key::from("funding"),
                Value::String(Arc::new(p.funding.as_str().to_owned())),
            );
            Value::Map(Map { map: Arc::new(m) })
        })
        .collect();
    ctx.add_variable_from_value("pos", Value::List(Arc::new(pos)));

    // today
    ctx.add_variable_from_value("today", Value::Timestamp(date_to_cel_ts(facts.today)));

    // vendor_paid_within(days)
    let recent = Arc::new(facts.vendor_recent_payments.clone());
    let today = facts.today;
    let currency = facts.bill.currency.clone();
    ctx.add_function("vendor_paid_within", move |days: i64| {
        vendor_paid_within(&recent, today, &currency, days)
            .map(Value::Int)
            .map_err(|e| ExecutionError::function_error("vendor_paid_within", e))
    })
    .expect("register vendor_paid_within");

    ctx
}

fn eval_bool(source: &str, ctx: &Context<'_, '_>) -> Result<bool, String> {
    let program = compile_checked(source, SchemaType::Bool)?;
    let val = program.execute(ctx).map_err(|e| format_exec_error(&e))?;
    match val {
        Value::Bool(b) => Ok(b),
        other => Err(format!("expected bool, got {other:?}")),
    }
}

fn eval_date(source: &str, ctx: &Context<'_, '_>) -> Result<NaiveDate, String> {
    let program = compile_checked(source, SchemaType::Timestamp)?;
    let val = program.execute(ctx).map_err(|e| format_exec_error(&e))?;
    match val {
        Value::Timestamp(ts) => Ok(cel_ts_to_date(ts)),
        Value::Null => Err("missing date".into()),
        other => Err(format!("expected date, got {other:?}")),
    }
}

fn format_exec_error(err: &ExecutionError) -> String {
    match err {
        ExecutionError::IterationBudgetExceeded { limit } => {
            format!("evaluation budget exceeded ({limit} iterations)")
        }
        other => other.to_string(),
    }
}

/// Evaluates every rule in `set` deterministically over `facts`.
///
/// Any rule that fails to evaluate (missing date, empty PO list, division by
/// zero, budget exceeded, etc.) becomes a `hold_for_person` error hold so a
/// broken rule never lets a bill slip through.
pub fn evaluate_rules(set: &RuleSet, facts: &RuleFacts) -> RuleEffects {
    let mut effects = RuleEffects::default();
    if set.rules.is_empty() {
        return effects;
    }
    let ctx = build_context(facts);
    for rule in &set.rules {
        let matched = match eval_bool(&rule.when, &ctx) {
            Ok(b) => b,
            Err(err) => {
                effects.holds.push(RuleHold {
                    rule: rule.name.clone(),
                    reason: format!("rule {} could not be evaluated: {err}", rule.name),
                    is_error: true,
                });
                continue;
            }
        };
        if !matched {
            continue;
        }
        let mut approval_ord = 0usize;
        let mut wait_ord = 0usize;
        for action in &rule.then {
            match action {
                Action::RequireApproval {
                    person,
                    role,
                    count,
                } => {
                    let step_id = rule_approval_step_id(&rule.name, approval_ord);
                    approval_ord += 1;
                    let kind = if let Some(actor) = person {
                        RuleApprovalKind::Person {
                            actor: actor.trim().to_owned(),
                        }
                    } else if let Some(role_name) = role {
                        RuleApprovalKind::Role {
                            role: role_name.trim().to_owned(),
                            count: count.unwrap_or(1),
                        }
                    } else {
                        effects.holds.push(RuleHold {
                            rule: rule.name.clone(),
                            reason: format!(
                                "rule {} could not be evaluated: invalid require_approval action",
                                rule.name
                            ),
                            is_error: true,
                        });
                        continue;
                    };
                    effects.approvals.push(RuleApproval {
                        rule: rule.name.clone(),
                        step_id,
                        kind,
                        role_actors: Vec::new(),
                    });
                }
                Action::WaitUntil { date } => match eval_date(date, &ctx) {
                    Ok(until) => {
                        let step_id = rule_wait_step_id(&rule.name, wait_ord);
                        wait_ord += 1;
                        effects.waits.push(RuleWait {
                            rule: rule.name.clone(),
                            step_id,
                            until,
                        });
                    }
                    Err(err) => {
                        effects.holds.push(RuleHold {
                            rule: rule.name.clone(),
                            reason: format!("rule {} could not be evaluated: {err}", rule.name),
                            is_error: true,
                        });
                    }
                },
                Action::PayBy { date } => match eval_date(date, &ctx) {
                    Ok(d) => {
                        effects.pay_by.push(RulePayBy {
                            rule: rule.name.clone(),
                            date: d,
                        });
                    }
                    Err(err) => {
                        effects.holds.push(RuleHold {
                            rule: rule.name.clone(),
                            reason: format!("rule {} could not be evaluated: {err}", rule.name),
                            is_error: true,
                        });
                    }
                },
                Action::HoldForPerson { reason } => {
                    effects.holds.push(RuleHold {
                        rule: rule.name.clone(),
                        reason: reason.trim().to_owned(),
                        is_error: false,
                    });
                }
                Action::NoTransfer { reason } => {
                    effects.no_transfers.push(RuleNoTransfer {
                        rule: rule.name.clone(),
                        reason: reason.trim().to_owned(),
                    });
                }
                Action::Flag { reason } => {
                    effects.flags.push(RuleFlag {
                        rule: rule.name.clone(),
                        reason: reason.trim().to_owned(),
                    });
                }
            }
        }
    }
    effects
}

// ── Mechanical Plain-English Rendering ───────────────────────────────────────

/// Side-by-side human description and mechanical rendering of a single rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleReading {
    pub name: String,
    pub description: String,
    pub when_cel: String,
    pub when_reading: String,
    pub then_readings: Vec<String>,
    pub mechanical_reading: String,
}

pub fn describe_rule(rule: &Rule) -> RuleReading {
    let when_reading = render_cel_expr(&rule.when);
    let then_readings: Vec<String> = rule.then.iter().map(render_action).collect();
    let mechanical_reading = format!("When {when_reading}: {}.", then_readings.join("; "));
    RuleReading {
        name: rule.name.clone(),
        description: rule.description.clone(),
        when_cel: rule.when.clone(),
        when_reading,
        then_readings,
        mechanical_reading,
    }
}

pub fn describe_rule_set(set: &RuleSet) -> Vec<RuleReading> {
    set.rules.iter().map(describe_rule).collect()
}

fn render_action(action: &Action) -> String {
    match action {
        Action::RequireApproval {
            person: Some(actor),
            ..
        } => format!("require approval from {}", actor.trim()),
        Action::RequireApproval {
            role: Some(role),
            count,
            ..
        } => {
            let n = count.unwrap_or(1);
            let r = role.trim();
            if n == 1 {
                format!("require 1 approval from role \"{r}\"")
            } else {
                format!("require {n} approvals from role \"{r}\"")
            }
        }
        Action::RequireApproval { .. } => "require approval".into(),
        Action::WaitUntil { date } => format!("wait until {}", render_cel_expr(date)),
        Action::PayBy { date } => format!("mark pay-by {}", render_cel_expr(date)),
        Action::HoldForPerson { reason } => {
            format!("hold for a person to release ({:?})", reason.trim())
        }
        Action::NoTransfer { reason } => {
            format!(
                "send no transfer; mark paid elsewhere ({:?})",
                reason.trim()
            )
        }
        Action::Flag { reason } => format!("flag bill ({:?})", reason.trim()),
    }
}

fn render_cel_expr(source: &str) -> String {
    match render_env().compile(source.trim()) {
        Ok(program) => render_ast(program.expression()),
        Err(_) => source.trim().to_owned(),
    }
}

fn render_ast(expr: &IdedExpr) -> String {
    match &expr.expr {
        Expr::Literal(lit) => match lit {
            LiteralValue::Boolean(b) => b.inner().to_string(),
            LiteralValue::Int(i) => i.inner().to_string(),
            LiteralValue::UInt(u) => u.inner().to_string(),
            LiteralValue::Double(d) => format!("{}", d.inner()),
            LiteralValue::String(s) => format!("{:?}", s.inner()),
            LiteralValue::Null => "null".into(),
            LiteralValue::Bytes(_) => "bytes".into(),
        },
        Expr::Ident(name) => match name.as_str() {
            "today" => "today's company date".into(),
            "pos" => "the purchase orders".into(),
            other => other.to_owned(),
        },
        Expr::Select(sel) => {
            let base = render_ast(&sel.operand);
            match (base.as_str(), sel.field.as_str()) {
                ("bill", "payable") => "the bill's payable amount".into(),
                ("bill", "currency") => "the bill's currency".into(),
                ("bill", "invoice_date") => "the bill's invoice date".into(),
                ("bill", "due_date") => "the bill's due date".into(),
                ("bill", "entered_by") => "who entered the bill".into(),
                ("bill", "line_count") => "the bill's line count".into(),
                ("vendor", "id") => "the vendor's ID".into(),
                ("vendor", "name") => "the vendor's name".into(),
                ("vendor", "groups") => "the vendor's groups".into(),
                ("vendor", "terms_days") => "the vendor's payment terms (days)".into(),
                ("vendor", "payments_count") => "the vendor's prior payment count".into(),
                ("vendor", "payee_age_days") => "the vendor's payee age (days)".into(),
                (_, "period_start") => format!("{base}'s period start"),
                (_, "period_end") => format!("{base}'s period end"),
                (_, "funding") => format!("{base}'s funding status"),
                (_, "number") => format!("{base}'s PO number"),
                _ => format!("{base}.{}", sel.field),
            }
        }
        Expr::List(list) => {
            let parts: Vec<String> = list.elements.iter().map(render_ast).collect();
            format!("[{}]", parts.join(", "))
        }
        Expr::Call(call) => render_call(call),
        _ => "expression".into(),
    }
}

fn render_call(call: &CallExpr) -> String {
    if let Some(target) = &call.target {
        if matches!(&target.expr, Expr::Ident(ns) if ns == "math") {
            let arg_text = call
                .args
                .iter()
                .map(render_ast)
                .collect::<Vec<_>>()
                .join(", ");
            return match call.func_name.as_str() {
                "least" => format!("the earliest/minimum of ({arg_text})"),
                "greatest" => format!("the latest/maximum of ({arg_text})"),
                other => format!("math.{other}({arg_text})"),
            };
        }
        let recv = render_ast(target);
        match (call.func_name.as_str(), call.args.as_slice()) {
            ("exists", [var, pred]) => {
                return format!(
                    "any item {} in {recv} satisfies ({})",
                    render_ast(var),
                    render_ast(pred)
                );
            }
            ("all", [var, pred]) => {
                return format!(
                    "every item {} in {recv} satisfies ({})",
                    render_ast(var),
                    render_ast(pred)
                );
            }
            ("map", [var, body]) => {
                return format!(
                    "{} for each {} in {recv}",
                    render_ast(body),
                    render_ast(var)
                );
            }
            ("filter", [var, pred]) => {
                return format!(
                    "items {} in {recv} where ({})",
                    render_ast(var),
                    render_ast(pred)
                );
            }
            ("contains", [arg]) => return format!("{recv} contains {}", render_ast(arg)),
            ("startsWith", [arg]) => return format!("{recv} starts with {}", render_ast(arg)),
            ("endsWith", [arg]) => return format!("{recv} ends with {}", render_ast(arg)),
            _ => {
                let args = call
                    .args
                    .iter()
                    .map(render_ast)
                    .collect::<Vec<_>>()
                    .join(", ");
                return format!("{recv}.{}({args})", call.func_name);
            }
        }
    }

    match (call.func_name.as_str(), call.args.as_slice()) {
        (operators::LOGICAL_AND, [a, b]) => format!("{} and {}", render_ast(a), render_ast(b)),
        (operators::LOGICAL_OR, [a, b]) => format!("{} or {}", render_ast(a), render_ast(b)),
        (operators::LOGICAL_NOT, [a]) => {
            if let Expr::Call(inner) = &a.expr
                && inner.func_name == operators::IN
                && inner.args.len() == 2
                && render_ast(&inner.args[1]) == "the vendor's groups"
            {
                return format!("the vendor is not in group {}", render_ast(&inner.args[0]));
            }
            format!("not ({})", render_ast(a))
        }
        (operators::IN, [elem, list]) => {
            let list_text = render_ast(list);
            if list_text == "the vendor's groups" {
                format!("the vendor is in group {}", render_ast(elem))
            } else {
                format!("{} is in {list_text}", render_ast(elem))
            }
        }
        (operators::EQUALS, [a, b]) => format!("{} equals {}", render_ast(a), render_ast(b)),
        (operators::NOT_EQUALS, [a, b]) => {
            format!("{} does not equal {}", render_ast(a), render_ast(b))
        }
        (operators::GREATER, [a, b]) => {
            format!("{} is greater than {}", render_ast(a), render_ast(b))
        }
        (operators::GREATER_EQUALS, [a, b]) => {
            format!("{} is at least {}", render_ast(a), render_ast(b))
        }
        (operators::LESS, [a, b]) => format!("{} is less than {}", render_ast(a), render_ast(b)),
        (operators::LESS_EQUALS, [a, b]) => {
            format!("{} is at most {}", render_ast(a), render_ast(b))
        }
        (operators::ADD, [a, b]) => format!("{} plus {}", render_ast(a), render_ast(b)),
        (operators::SUBSTRACT, [a, b]) => format!("{} minus {}", render_ast(a), render_ast(b)),
        (operators::MULTIPLY, [a, b]) => format!("{} times {}", render_ast(a), render_ast(b)),
        (operators::DIVIDE, [a, b]) => format!("{} divided by {}", render_ast(a), render_ast(b)),
        ("usd", [a]) => match &a.expr {
            Expr::Literal(LiteralValue::Int(i)) => usd_int(*i.inner())
                .map(crate::workflow::dollars)
                .unwrap_or_else(|_| format!("${}", i.inner())),
            Expr::Literal(LiteralValue::Double(d)) => usd_double(*d.inner())
                .map(crate::workflow::dollars)
                .unwrap_or_else(|_| format!("${}", d.inner())),
            _ => format!("usd({})", render_ast(a)),
        },
        ("days", [a]) => match &a.expr {
            Expr::Literal(LiteralValue::Int(i)) if *i.inner() == 1 => "1 day".into(),
            Expr::Literal(LiteralValue::Int(i)) => format!("{} days", i.inner()),
            _ => format!("{} days", render_ast(a)),
        },
        ("business_days_before", [d, n]) => match &n.expr {
            Expr::Literal(LiteralValue::Int(i)) if *i.inner() == 1 => {
                format!("1 business day before {}", render_ast(d))
            }
            Expr::Literal(LiteralValue::Int(i)) => {
                format!("{} business days before {}", i.inner(), render_ast(d))
            }
            _ => format!("{} business days before {}", render_ast(n), render_ast(d)),
        },
        ("vendor_paid_within", [n]) => match &n.expr {
            Expr::Literal(LiteralValue::Int(i)) if *i.inner() == 1 => {
                "amount paid to the vendor in the last 1 day".into()
            }
            Expr::Literal(LiteralValue::Int(i)) => {
                format!("amount paid to the vendor in the last {} days", i.inner())
            }
            _ => format!(
                "amount paid to the vendor in the last {} days",
                render_ast(n)
            ),
        },
        (name, args) => {
            let rendered = args.iter().map(render_ast).collect::<Vec<_>>().join(", ");
            format!("{name}({rendered})")
        }
    }
}

/// Documented typed fact schema exposed to callers and MCP agents.
pub fn fact_schema() -> serde_json::Value {
    serde_json::json!({
        "facts": {
            "bill": {
                "payable": "int (cents, derived after disputes and credits)",
                "currency": "string (ISO 4217, e.g. \"USD\")",
                "invoice_date": "date (timestamp at UTC midnight)",
                "due_date": "date | null",
                "entered_by": "string (actor name)",
                "line_count": "int"
            },
            "vendor": {
                "id": "string (UUID)",
                "name": "string",
                "groups": "list<string> (person-only vendor groups)",
                "terms_days": "int (0 if unset)",
                "payments_count": "int",
                "payee_age_days": "int (0 if no active payee)"
            },
            "pos": "list<{ number: string, period_start: date | null, period_end: date | null, funding: \"full\" | \"held\" | \"partial\" | \"none\" }>",
            "today": "date (company calendar date)"
        },
        "helpers": {
            "days(n)": "duration of n days",
            "usd(dollars)": "int cents (dollars * 100)",
            "business_days_before(date, n)": "date, n Mon-Fri business days before date",
            "math.least(list)": "minimum int, double, or date in a non-empty list",
            "math.greatest(list)": "maximum int, double, or date in a non-empty list",
            "vendor_paid_within(days)": "int cents paid to this vendor in this currency over the last N days (1-366)"
        },
        "actions": [
            "require_approval(person: \"<actor>\")",
            "require_approval(role: \"approver\" | \"admin\", count: n)",
            "wait_until(<date expr>)",
            "pay_by(<date expr>)",
            "hold_for_person(\"<reason>\")",
            "no_transfer(\"<reason>\")",
            "flag(\"<reason>\")"
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn base_facts() -> RuleFacts {
        RuleFacts {
            bill: BillFact {
                payable: 100_000,
                currency: "USD".into(),
                invoice_date: d(2026, 12, 10),
                due_date: Some(d(2026, 12, 21)),
                entered_by: "agent-ap".into(),
                line_count: 2,
            },
            vendor: VendorFact {
                id: Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap(),
                name: "Ridgeway Electric".into(),
                groups: vec![],
                terms_days: 0,
                payments_count: 5,
                payee_age_days: 90,
            },
            pos: vec![PoFact {
                number: "PO-100".into(),
                period_start: Some(d(2026, 12, 15)),
                period_end: Some(d(2026, 12, 31)),
                funding: PoFundingLevel::Full,
            }],
            today: d(2026, 12, 10),
            vendor_recent_payments: vec![],
        }
    }

    fn one_rule(name: &str, when: &str, then: Vec<Action>) -> RuleSet {
        let set = RuleSet {
            rules: vec![Rule {
                name: name.into(),
                description: format!("Description for {name}"),
                when: when.into(),
                then,
            }],
        };
        validate_rule_set(&set).unwrap_or_else(|e| panic!("rule {name} failed validation: {e}"));
        set
    }

    #[test]
    fn example_1_subcontractor_wait_before_job() {
        let set = one_rule(
            "subcontractor_lead",
            r#""subcontractor" in vendor.groups"#,
            vec![Action::WaitUntil {
                date: "math.least(pos.map(p, p.period_start)) - days(2)".into(),
            }],
        );
        let mut f = base_facts();
        f.vendor.groups = vec!["subcontractor".into()];
        f.pos.push(PoFact {
            number: "PO-101".into(),
            period_start: Some(d(2026, 12, 12)),
            period_end: Some(d(2026, 12, 20)),
            funding: PoFundingLevel::Held,
        });
        let eff = evaluate_rules(&set, &f);
        assert!(eff.holds.is_empty());
        assert_eq!(eff.waits.len(), 1);
        assert_eq!(eff.waits[0].until, d(2026, 12, 10)); // Dec 12 - 2 days
    }

    #[test]
    fn example_2_rental_wait_until_period_end() {
        let set = one_rule(
            "rental_after_period",
            r#""rental" in vendor.groups"#,
            vec![Action::WaitUntil {
                date: "math.greatest(pos.map(p, p.period_end))".into(),
            }],
        );
        let mut f = base_facts();
        f.vendor.groups = vec!["rental".into()];
        f.pos.push(PoFact {
            number: "PO-202".into(),
            period_start: Some(d(2026, 12, 1)),
            period_end: Some(d(2027, 1, 15)),
            funding: PoFundingLevel::Full,
        });
        let eff = evaluate_rules(&set, &f);
        assert!(eff.holds.is_empty());
        assert_eq!(eff.waits.len(), 1);
        assert_eq!(eff.waits[0].until, d(2027, 1, 15));
    }

    #[test]
    fn example_3_over_5000_hold_for_person() {
        let set = one_rule(
            "over_5k",
            "bill.payable > usd(5000)",
            vec![Action::HoldForPerson {
                reason: "over $5,000".into(),
            }],
        );
        let mut f = base_facts();
        f.bill.payable = 500_000;
        assert!(evaluate_rules(&set, &f).holds.is_empty());
        f.bill.payable = 500_001;
        let eff = evaluate_rules(&set, &f);
        assert_eq!(eff.holds.len(), 1);
        assert_eq!(eff.holds[0].reason, "over $5,000");
        assert!(!eff.holds[0].is_error);
    }

    #[test]
    fn example_4_over_20000_two_approvers() {
        let set = one_rule(
            "over_20k",
            "bill.payable > usd(20000)",
            vec![Action::RequireApproval {
                person: None,
                role: Some("approver".into()),
                count: Some(2),
            }],
        );
        let mut f = base_facts();
        f.bill.payable = 2_000_001;
        let eff = evaluate_rules(&set, &f);
        assert_eq!(eff.approvals.len(), 1);
        assert_eq!(
            eff.approvals[0].kind,
            RuleApprovalKind::Role {
                role: "approver".into(),
                count: 2
            }
        );
    }

    #[test]
    fn example_5_pay_on_terms_not_early() {
        let set = one_rule(
            "pay_on_terms",
            "vendor.terms_days > 0",
            vec![
                Action::WaitUntil {
                    date: "business_days_before(bill.due_date, 3)".into(),
                },
                Action::PayBy {
                    date: "bill.due_date".into(),
                },
            ],
        );
        let mut f = base_facts();
        f.vendor.terms_days = 30;
        // Monday Dec 21 -> 3 business days before is Wed Dec 16.
        f.bill.due_date = Some(d(2026, 12, 21));
        let eff = evaluate_rules(&set, &f);
        assert!(eff.holds.is_empty());
        assert_eq!(eff.waits[0].until, d(2026, 12, 16));
        assert_eq!(eff.pay_by[0].date, d(2026, 12, 21));
    }

    #[test]
    fn example_6_vendor_paid_outside_no_transfer() {
        let set = one_rule(
            "card_vendor",
            r#"vendor.id == "11111111-1111-1111-1111-111111111111""#,
            vec![Action::NoTransfer {
                reason: "paid on card".into(),
            }],
        );
        let eff = evaluate_rules(&set, &base_facts());
        assert_eq!(eff.no_transfers.len(), 1);
        assert_eq!(eff.no_transfers[0].reason, "paid on card");
    }

    #[test]
    fn example_7_new_payee_needs_owner() {
        let set = one_rule(
            "new_payee_owner",
            "vendor.payments_count == 0 || vendor.payee_age_days < 30",
            vec![Action::RequireApproval {
                person: Some("owner".into()),
                role: None,
                count: None,
            }],
        );
        let mut f = base_facts();
        assert!(evaluate_rules(&set, &f).approvals.is_empty());
        f.vendor.payments_count = 0;
        assert_eq!(evaluate_rules(&set, &f).approvals.len(), 1);
        f.vendor.payments_count = 3;
        f.vendor.payee_age_days = 15;
        assert_eq!(evaluate_rules(&set, &f).approvals.len(), 1);
    }

    #[test]
    fn example_8_weekly_cap() {
        let set = one_rule(
            "weekly_cap",
            "vendor_paid_within(7) + bill.payable > usd(10000)",
            vec![Action::HoldForPerson {
                reason: "weekly cap".into(),
            }],
        );
        let mut f = base_facts();
        f.today = d(2026, 12, 18);
        f.bill.payable = 400_000; // $4,000
        f.vendor_recent_payments = vec![
            VendorPaymentFact {
                paid_on: d(2026, 12, 15), // within 7 days
                amount_cents: 700_000,
                currency: "USD".into(),
            },
            VendorPaymentFact {
                paid_on: d(2026, 12, 10), // 8 days ago -> outside 7-day window
                amount_cents: 900_000,
                currency: "USD".into(),
            },
            VendorPaymentFact {
                paid_on: d(2026, 12, 16), // different currency -> ignored
                amount_cents: 5_000_000,
                currency: "EUR".into(),
            },
        ];
        let eff = evaluate_rules(&set, &f);
        assert_eq!(eff.holds.len(), 1);
        assert_eq!(eff.holds[0].reason, "weekly cap");

        // Advance clock to Dec 22 -> Dec 15 payment is 7 days ago, rolled off.
        f.today = d(2026, 12, 22);
        assert!(evaluate_rules(&set, &f).holds.is_empty());
    }

    #[test]
    fn example_9_invoice_before_job_flagged_unless_prepay() {
        let set = one_rule(
            "early_invoice",
            r#"pos.exists(p, bill.invoice_date < p.period_start) && !("prepay" in vendor.groups)"#,
            vec![Action::Flag {
                reason: "invoice dated before the job".into(),
            }],
        );
        let mut f = base_facts();
        // invoice_date Dec 10 < period_start Dec 15
        let eff = evaluate_rules(&set, &f);
        assert_eq!(eff.flags.len(), 1);
        assert_eq!(eff.flags[0].reason, "invoice dated before the job");

        f.vendor.groups = vec!["prepay".into()];
        assert!(evaluate_rules(&set, &f).flags.is_empty());
    }

    #[test]
    fn evaluation_error_holds_the_bill() {
        // Missing due_date when wait_until reads bill.due_date -> hold_for_person error.
        let set = one_rule(
            "pay_on_terms",
            "vendor.terms_days > 0",
            vec![Action::WaitUntil {
                date: "business_days_before(bill.due_date, 3)".into(),
            }],
        );
        let mut f = base_facts();
        f.vendor.terms_days = 30;
        f.bill.due_date = None;
        let eff = evaluate_rules(&set, &f);
        assert_eq!(eff.holds.len(), 1);
        assert!(eff.holds[0].is_error);
        assert!(
            eff.holds[0]
                .reason
                .starts_with("rule pay_on_terms could not be evaluated:"),
            "{}",
            eff.holds[0].reason
        );

        // Empty pos list in math.least -> hold_for_person error.
        let set2 = one_rule(
            "sub_wait",
            r#""subcontractor" in vendor.groups"#,
            vec![Action::WaitUntil {
                date: "math.least(pos.map(p, p.period_start)) - days(2)".into(),
            }],
        );
        let mut f2 = base_facts();
        f2.vendor.groups = vec!["subcontractor".into()];
        f2.pos.clear();
        let eff2 = evaluate_rules(&set2, &f2);
        assert_eq!(eff2.holds.len(), 1);
        assert!(eff2.holds[0].is_error);
    }

    #[test]
    fn budget_stops_pathological_expressions() {
        // 1. Nested comprehensions exceeding MAX_ITERATIONS -> runtime error -> error hold.
        let nested = one_rule(
            "nested_loops",
            "pos.exists(a, pos.exists(b, pos.exists(c, a.number == b.number && b.number == c.number && false)))",
            vec![Action::Flag {
                reason: "never".into(),
            }],
        );
        let mut f = base_facts();
        // 12 * 12 * 12 = 1728 > 1000 iterations.
        f.pos = (0..12)
            .map(|i| PoFact {
                number: format!("PO-{i}"),
                period_start: Some(d(2026, 12, 1)),
                period_end: Some(d(2026, 12, 31)),
                funding: PoFundingLevel::Full,
            })
            .collect();
        let eff = evaluate_rules(&nested, &f);
        assert_eq!(eff.holds.len(), 1);
        assert!(eff.holds[0].is_error);
        assert!(
            eff.holds[0].reason.contains("budget"),
            "expected budget error, got {}",
            eff.holds[0].reason
        );

        // 2. Excessively deep nesting rejected at validation time.
        let mut deep_expr = "bill.payable".to_owned();
        for _ in 0..40 {
            deep_expr = format!("(1 + {deep_expr})");
        }
        let bad_deep = RuleSet {
            rules: vec![Rule {
                name: "too_deep".into(),
                description: "deep".into(),
                when: format!("{deep_expr} > 0"),
                then: vec![Action::Flag { reason: "x".into() }],
            }],
        };
        assert!(validate_rule_set(&bad_deep).is_err());

        // 3. Excessively large AST rejected at validation time.
        let wide = vec!["bill.payable > 0"; 120].join(" && ");
        let bad_wide = RuleSet {
            rules: vec![Rule {
                name: "too_wide".into(),
                description: "wide".into(),
                when: wide,
                then: vec![Action::Flag { reason: "x".into() }],
            }],
        };
        assert!(validate_rule_set(&bad_wide).is_err());
    }

    #[test]
    fn evaluation_is_deterministic() {
        let set = RuleSet {
            rules: vec![
                Rule {
                    name: "r1".into(),
                    description: "over 5k".into(),
                    when: "bill.payable > usd(5000)".into(),
                    then: vec![Action::HoldForPerson {
                        reason: "over $5,000".into(),
                    }],
                },
                Rule {
                    name: "r2".into(),
                    description: "terms".into(),
                    when: "vendor.terms_days > 0".into(),
                    then: vec![
                        Action::WaitUntil {
                            date: "business_days_before(bill.due_date, 3)".into(),
                        },
                        Action::PayBy {
                            date: "bill.due_date".into(),
                        },
                    ],
                },
            ],
        };
        let mut f = base_facts();
        f.bill.payable = 750_000;
        f.vendor.terms_days = 30;
        let first = evaluate_rules(&set, &f);
        for _ in 0..20 {
            assert_eq!(evaluate_rules(&set, &f), first);
        }
    }

    #[test]
    fn business_days_before_across_weekends() {
        // Mon 2026-12-21:
        // 0 business days before -> Mon Dec 21
        assert_eq!(
            business_days_before(d(2026, 12, 21), 0).unwrap(),
            d(2026, 12, 21)
        );
        // 1 business day before Mon -> Fri Dec 18
        assert_eq!(
            business_days_before(d(2026, 12, 21), 1).unwrap(),
            d(2026, 12, 18)
        );
        // 3 business days before Mon -> Wed Dec 16
        assert_eq!(
            business_days_before(d(2026, 12, 21), 3).unwrap(),
            d(2026, 12, 16)
        );
        // 6 business days before Mon -> Fri Dec 11 (crosses two weekends!)
        assert_eq!(
            business_days_before(d(2026, 12, 21), 6).unwrap(),
            d(2026, 12, 11)
        );
        // Sun Dec 20: 1 business day before -> Fri Dec 18
        assert_eq!(
            business_days_before(d(2026, 12, 20), 1).unwrap(),
            d(2026, 12, 18)
        );
        // Sat Dec 19: 1 business day before -> Fri Dec 18
        assert_eq!(
            business_days_before(d(2026, 12, 19), 1).unwrap(),
            d(2026, 12, 18)
        );
        // Negative fails
        assert!(business_days_before(d(2026, 12, 21), -1).is_err());
    }

    #[test]
    fn static_type_checker_rejects_unknown_fields_and_bad_types() {
        for bad_when in [
            "bill.custom.foo == 'bar'",
            "vendor.custom.tier == 'gold'",
            "bill.memo == 'secret'",
            "now > today",
            "bill.payable",
            r#"bill.payable > "5000""#,
            "unknown_var == 1",
            "vendor_paid_within(999) > 0",
        ] {
            let set = RuleSet {
                rules: vec![Rule {
                    name: "bad".into(),
                    description: "bad".into(),
                    when: bad_when.into(),
                    then: vec![Action::Flag { reason: "x".into() }],
                }],
            };
            assert!(
                validate_rule_set(&set).is_err(),
                "expected validation error for {bad_when}"
            );
        }
        // wait_until with non-date fails static check
        let bad_wait = RuleSet {
            rules: vec![Rule {
                name: "bad_wait".into(),
                description: "bad wait".into(),
                when: "true".into(),
                then: vec![Action::WaitUntil {
                    date: "bill.payable".into(),
                }],
            }],
        };
        assert!(validate_rule_set(&bad_wait).is_err());
    }

    #[test]
    fn mechanical_reading_renders_plain_english() {
        let set = one_rule(
            "over_5k",
            "bill.payable > usd(5000)",
            vec![Action::HoldForPerson {
                reason: "over $5,000".into(),
            }],
        );
        let reading = describe_rule(&set.rules[0]);
        assert!(
            reading.when_reading.contains("$5,000.00"),
            "{}",
            reading.when_reading
        );
        assert!(
            reading.mechanical_reading.contains("hold for a person"),
            "{}",
            reading.mechanical_reading
        );
    }

    /// Payability rank: higher means more payable.
    /// Blocked (approval/hold/wait_for/wait_until) = 0,
    /// AwaitingRelease = 1,
    /// ReadyToPay = 2,
    /// Released = 3.
    fn payability_rank(status: &crate::workflow::Status) -> u8 {
        use crate::workflow::Status;
        match status {
            Status::AwaitingApproval { .. }
            | Status::Held { .. }
            | Status::WaitingFor { .. }
            | Status::WaitingUntil { .. } => 0,
            Status::AwaitingRelease { .. } => 1,
            Status::ReadyToPay => 2,
            Status::Released { .. } => 3,
        }
    }

    #[test]
    fn rules_never_make_a_bill_more_payable_than_without_them() {
        use crate::workflow::{
            Approval, AutoPayLimit, Facts, PoPeriodEnd, Signal, Workflow, evaluate,
        };
        use chrono::DateTime;
        use serde_json::json;

        let workflows: Vec<Workflow> = vec![
            serde_json::from_value(json!({"steps": [
                {"id": "pay", "type": "pay", "release": "auto"}
            ]}))
            .unwrap(),
            serde_json::from_value(json!({"steps": [
                {"id": "pay", "type": "pay", "release": "manual"}
            ]}))
            .unwrap(),
            serde_json::from_value(json!({"steps": [
                {"id": "mgr", "type": "approve", "approvers": ["alice"]},
                {"id": "pay", "type": "pay", "release": "auto"}
            ]}))
            .unwrap(),
            serde_json::from_value(json!({"steps": [
                {"id": "fund", "type": "wait_for", "signal": "customer_funded"},
                {"id": "pay", "type": "pay", "release": "auto"}
            ]}))
            .unwrap(),
            serde_json::from_value(json!({"steps": [
                {"id": "period", "type": "wait_until", "what": "po_period_end"},
                {"id": "pay", "type": "pay", "release": "auto"}
            ]}))
            .unwrap(),
        ];

        let rule_sets = vec![
            one_rule(
                "r_hold",
                "bill.payable > usd(100)",
                vec![Action::HoldForPerson {
                    reason: "big".into(),
                }],
            ),
            one_rule(
                "r_wait",
                "true",
                vec![Action::WaitUntil {
                    date: "today + days(5)".into(),
                }],
            ),
            one_rule(
                "r_wait_past",
                "true",
                vec![Action::WaitUntil {
                    date: "today - days(2)".into(),
                }],
            ),
            one_rule(
                "r_approve_person",
                "true",
                vec![Action::RequireApproval {
                    person: Some("owner".into()),
                    role: None,
                    count: None,
                }],
            ),
            one_rule(
                "r_approve_role",
                "true",
                vec![Action::RequireApproval {
                    person: None,
                    role: Some("approver".into()),
                    count: Some(2),
                }],
            ),
            one_rule(
                "r_no_transfer",
                "true",
                vec![Action::NoTransfer {
                    reason: "paid elsewhere".into(),
                }],
            ),
            one_rule(
                "r_flag",
                "true",
                vec![Action::Flag {
                    reason: "note".into(),
                }],
            ),
            one_rule(
                "r_pay_by",
                "true",
                vec![Action::PayBy {
                    date: "today + days(1)".into(),
                }],
            ),
            // Error-producing rule (empty POs or missing due_date)
            one_rule(
                "r_broken",
                "true",
                vec![Action::WaitUntil {
                    date: "business_days_before(bill.due_date, 2)".into(),
                }],
            ),
        ];

        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let today = crate::calendar::local_date(now, chrono_tz::UTC);
        let mut checked = 0usize;

        for wf in &workflows {
            for amount in [5_000i64, 600_000] {
                for currency in ["USD", "EUR"] {
                    for overridden in [false, true] {
                        for release_by_person in [false, true] {
                            for has_approval in [false, true] {
                                for has_signal in [false, true] {
                                    for has_due_date in [false, true] {
                                        let approvals: Vec<Approval> = if has_approval {
                                            vec![Approval {
                                                step_id: "mgr".into(),
                                                actor: "alice".into(),
                                                at: now,
                                            }]
                                        } else {
                                            vec![]
                                        };
                                        let signals: Vec<Signal> = if has_signal {
                                            vec![Signal {
                                                key: "customer_funded".into(),
                                                at: now,
                                            }]
                                        } else {
                                            vec![]
                                        };
                                        let po_ends = [PoPeriodEnd {
                                            po_number: "PO-1".into(),
                                            period_end: Some(today - Duration::days(1)),
                                        }];
                                        let base = Facts {
                                            amount_cents: amount,
                                            currency: currency.into(),
                                            received_at: now - Duration::days(2),
                                            approvals: &approvals,
                                            signals: &signals,
                                            released_at: None,
                                            release_by_person,
                                            card_funding_withdrawn: None,
                                            payable_by_override: overridden,
                                            declared_paid_outside: None,
                                            card_conflict: None,
                                            auto_pay_bank: None,
                                            disputed: None,
                                            credited: None,
                                            payable_cents: amount,
                                            customer_funded: None,
                                            po_period_ends: &po_ends,
                                            auto_pay_limit: AutoPayLimit::effective(None, None),
                                            today,
                                            time_zone: chrono_tz::UTC,
                                            now,
                                            rule_effects: None,
                                        };
                                        let without = evaluate(wf, &base);
                                        let base_rank = payability_rank(&without.status);

                                        let mut rf = base_facts();
                                        rf.bill.payable = amount;
                                        rf.bill.currency = currency.into();
                                        rf.bill.due_date =
                                            has_due_date.then_some(today + Duration::days(10));
                                        rf.today = today;

                                        for rs in &rule_sets {
                                            let eff = evaluate_rules(rs, &rf);
                                            let with_facts = Facts {
                                                rule_effects: Some(&eff),
                                                ..base.clone()
                                            };
                                            let with = evaluate(wf, &with_facts);
                                            let with_rank = payability_rank(&with.status);
                                            assert!(
                                                with_rank <= base_rank,
                                                "rule {:?} made bill MORE payable: without={:?} (rank {base_rank}) -> with={:?} (rank {with_rank})",
                                                rs.rules[0].name,
                                                without.status,
                                                with.status
                                            );
                                            checked += 1;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(checked >= 2000, "checked {checked} combinations");
    }

    #[test]
    fn rule_approval_respects_one_approval_per_person_and_submitter_cannot_approve() {
        use crate::duties::{self, Context as DutyCtx, Refusal, Rules};
        use crate::workflow::{Approval, AutoPayLimit, Facts, Status, Workflow, evaluate};
        use chrono::DateTime;
        use serde_json::json;

        let wf: Workflow = serde_json::from_value(json!({"steps": [
            {"id": "pay", "type": "pay", "release": "auto"}
        ]}))
        .unwrap();
        let set = one_rule(
            "over_20k",
            "bill.payable > usd(20000)",
            vec![Action::RequireApproval {
                person: None,
                role: Some("approver".into()),
                count: Some(2),
            }],
        );
        let mut rf = base_facts();
        rf.bill.payable = 2_500_000;
        let eff = evaluate_rules(&set, &rf);

        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let today = crate::calendar::local_date(now, chrono_tz::UTC);
        let eval_with = |approvals: &[Approval]| {
            evaluate(
                &wf,
                &Facts {
                    amount_cents: 2_500_000,
                    currency: "USD".into(),
                    received_at: now,
                    approvals,
                    signals: &[],
                    released_at: None,
                    release_by_person: false,
                    card_funding_withdrawn: None,
                    payable_by_override: false,
                    declared_paid_outside: None,
                    card_conflict: None,
                    auto_pay_bank: None,
                    disputed: None,
                    credited: None,
                    payable_cents: 2_500_000,
                    customer_funded: None,
                    po_period_ends: &[],
                    auto_pay_limit: AutoPayLimit::effective(Some(5_000_000), None),
                    today,
                    time_zone: chrono_tz::UTC,
                    now,
                    rule_effects: Some(&eff),
                },
            )
        };

        let people = vec!["alice".into(), "bob".into(), "carol".into()];
        // 0 approvals -> awaiting approval with rule_cause.
        let p0 = eval_with(&[]);
        assert!(matches!(
            &p0.status,
            Status::AwaitingApproval {
                step_id,
                rule_cause: Some(RuleCause { rule, action }),
                ..
            } if step_id == "rule:over_20k" && rule == "over_20k" && action == "require_approval"
        ));

        // Submitter cannot approve when rule is on.
        let t_sub = duties::turn(
            &DutyCtx {
                workflow: &wf,
                status: &p0.status,
                amount_cents: 2_500_000,
                currency: "USD",
                approvals: &[],
                entered_by: "alice",
                uploaded_by: &[],
                people: &people,
                rules: Rules {
                    submitter_cannot_approve: true,
                },
                rule_approvals: &eff.approvals,
            },
            "alice",
            true,
        )
        .unwrap();
        assert_eq!(t_sub.refusal, Some(Refusal::Entered));

        // Bob gives 1st approval -> still awaiting approval (needs 2); Bob can't approve twice.
        let one = [Approval {
            step_id: "rule:over_20k".into(),
            actor: "bob".into(),
            at: now,
        }];
        let p1 = eval_with(&one);
        assert!(matches!(p1.status, Status::AwaitingApproval { .. }));
        let t_bob = duties::turn(
            &DutyCtx {
                workflow: &wf,
                status: &p1.status,
                amount_cents: 2_500_000,
                currency: "USD",
                approvals: &one,
                entered_by: "alice",
                uploaded_by: &[],
                people: &people,
                rules: Rules {
                    submitter_cannot_approve: true,
                },
                rule_approvals: &eff.approvals,
            },
            "bob",
            true,
        )
        .unwrap();
        assert_eq!(t_bob.refusal, Some(Refusal::AlreadyApprovedStep));

        // Carol gives 2nd approval -> moves to ReadyToPay.
        let two = [
            one[0].clone(),
            Approval {
                step_id: "rule:over_20k".into(),
                actor: "carol".into(),
                at: now + Duration::minutes(5),
            },
        ];
        let p2 = eval_with(&two);
        assert_eq!(p2.status, Status::ReadyToPay);
    }

    #[test]
    fn extracts_referenced_vendor_groups_across_cel_forms() {
        let set = RuleSet {
            rules: vec![
                Rule {
                    name: "r1".into(),
                    description: "in check and negated check".into(),
                    when: r#""rental" in vendor.groups && !("prepay" in vendor.groups)"#.into(),
                    then: vec![Action::Flag {
                        reason: "check".into(),
                    }],
                },
                Rule {
                    name: "r2".into(),
                    description: "comprehension over vendor.groups".into(),
                    when: r#"vendor.groups.exists(g, g == "subcontractor" || g in ["freight", "crane"])"#
                        .into(),
                    then: vec![Action::Flag {
                        reason: "check".into(),
                    }],
                },
                Rule {
                    name: "r3".into(),
                    description: "comprehension over list of group names".into(),
                    when: r#"["utility", "telecom"].exists(g, g in vendor.groups)"#.into(),
                    then: vec![Action::WaitUntil {
                        date: r#""priority" in vendor.groups ? today + days(1) : today + days(3)"#
                            .into(),
                    }],
                },
                Rule {
                    name: "r4".into(),
                    description: "non-group string comparison ignored".into(),
                    when: r#"vendor.name == "Not A Group" && vendor.groups.size() > 0"#.into(),
                    then: vec![Action::Flag {
                        reason: "check".into(),
                    }],
                },
            ],
        };
        validate_rule_set(&set).unwrap();
        let refs = referenced_vendor_groups(&set);
        assert_eq!(
            refs,
            vec![
                ("r1".into(), "rental".into()),
                ("r1".into(), "prepay".into()),
                ("r2".into(), "subcontractor".into()),
                ("r2".into(), "freight".into()),
                ("r2".into(), "crane".into()),
                ("r3".into(), "utility".into()),
                ("r3".into(), "telecom".into()),
                ("r3".into(), "priority".into()),
            ]
        );
    }
}
