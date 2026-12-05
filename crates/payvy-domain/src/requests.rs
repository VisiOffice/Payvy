//! Request workflows: company-defined intake forms with an approval chain,
//! ending in an outcome (a new vendor, or a request about an existing one).
//!
//! A workflow is saved as an immutable version. A request pins the version it
//! started under, so editing a workflow never changes one already in flight.
//!
//! Like a bill's workflow, where a request stands is never stored:
//! [`evaluate`] derives each step's state from the request's answers and the
//! approvals given on its current revision. The web app mirrors `evaluate` to
//! show the approval milestones live while the requester fills in the form.
//!
//! Payvy never asks for bank routing or account numbers in a request. The
//! vendor gives those themselves through the payee invite once the vendor
//! exists; `account_number` here is the customer number the vendor bills
//! under.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Cents;
use crate::duties::{Slot, first_unfilled, slots_of};
use crate::workflow::{Require, dollars};

// ── Outcome & lifecycle ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Completing the request creates the vendor.
    NewVendor,
    /// The request is about a vendor that already exists (a renewal, a new
    /// contract); completing it files its documents with that vendor.
    ExistingVendor,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NewVendor => "new_vendor",
            Self::ExistingVendor => "existing_vendor",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "new_vendor" => Some(Self::NewVendor),
            "existing_vendor" => Some(Self::ExistingVendor),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Draft,
    Submitted,
    SentBack,
    Completed,
    Declined,
    Withdrawn,
}

impl Lifecycle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Submitted => "submitted",
            Self::SentBack => "sent_back",
            Self::Completed => "completed",
            Self::Declined => "declined",
            Self::Withdrawn => "withdrawn",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "draft" => Self::Draft,
            "submitted" => Self::Submitted,
            "sent_back" => Self::SentBack,
            "completed" => Self::Completed,
            "declined" => Self::Declined,
            "withdrawn" => Self::Withdrawn,
            _ => return None,
        })
    }
    /// The requester may still change the answers.
    pub fn editable(self) -> bool {
        matches!(self, Self::Draft | Self::SentBack)
    }
    /// Closed for good: nothing more happens to it.
    pub fn closed(self) -> bool {
        matches!(self, Self::Completed | Self::Declined | Self::Withdrawn)
    }
}

// ── Core fields ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendKind {
    OneTime,
    Recurring,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentMethod {
    Ach,
    Check,
    DomesticWire,
    Card,
    Other,
}

/// The structured fields every request has, so a completed request always
/// hands Payvy clean data. Unknown keys are refused: there is deliberately
/// no place here for bank routing or account details.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Core {
    /// Who owns the vendor relationship. Defaults to the requester.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_amount_cents: Option<Cents>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_kind: Option<SpendKind>,
    // new_vendor
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_name: Option<String>,
    /// Billing / remittance email.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terms_days: Option<i32>,
    /// The customer number the vendor bills this company under. Not a bank
    /// account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_method: Option<PaymentMethod>,
    // existing_vendor
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_id: Option<uuid::Uuid>,
}

/// Core fields a predicate may refer to, with what kind of value they hold.
const CORE_REFS: &[(&str, ValueKind)] = &[
    ("owner_actor", ValueKind::Text),
    ("purpose", ValueKind::Text),
    ("expected_amount_cents", ValueKind::Number),
    ("spend_kind", ValueKind::Text),
    ("vendor_name", ValueKind::Text),
    ("email", ValueKind::Text),
    ("terms_days", ValueKind::Number),
    ("preferred_method", ValueKind::Text),
];

/// Ids a custom field can't take: the core fields', and anything that
/// would hold bank details.
const RESERVED_IDS: &[&str] = &[
    "owner_actor",
    "purpose",
    "expected_amount_cents",
    "spend_kind",
    "vendor_name",
    "email",
    "phone",
    "website",
    "terms_days",
    "account_number",
    "preferred_method",
    "vendor_id",
];

/// Words that mean a field asks for bank details. A request never collects
/// them; the vendor enters them through the payee invite.
const BANK_WORDS: &[&str] = &[
    "routing",
    "aba",
    "iban",
    "swift",
    "bic",
    "sort code",
    "bank account",
    "account and routing",
];

impl Core {
    /// The value a predicate sees for a core field.
    fn value(&self, field: &str) -> Option<Value> {
        let v = match field {
            "owner_actor" => self.owner_actor.clone().map(Value::from),
            "purpose" => self.purpose.clone().map(Value::from),
            "expected_amount_cents" => self.expected_amount_cents.map(Value::from),
            "spend_kind" => self.spend_kind.map(|k| serde_json::to_value(k).unwrap()),
            "vendor_name" => self.vendor_name.clone().map(Value::from),
            "email" => self.email.clone().map(Value::from),
            "terms_days" => self.terms_days.map(Value::from),
            "preferred_method" => self
                .preferred_method
                .map(|m| serde_json::to_value(m).unwrap()),
            _ => None,
        };
        v.filter(|v| !matches!(v, Value::String(s) if s.trim().is_empty()))
    }
}

// ── Form definition ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocKind {
    W9,
    W8,
    OrderForm,
    Sow,
    Contract,
    Coi,
    Other,
}

impl DocKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::W9 => "w9",
            Self::W8 => "w8",
            Self::OrderForm => "order_form",
            Self::Sow => "sow",
            Self::Contract => "contract",
            Self::Coi => "coi",
            Self::Other => "other",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        serde_json::from_value(Value::from(s)).ok()
    }
    /// A tax form: what `require_w9` asks for.
    pub fn is_tax_form(self) -> bool {
        matches!(self, Self::W9 | Self::W8)
    }
    /// Whether a document of `self` may be filed under a file field asking
    /// for `field`: the same kind, either tax form for a tax-form field, or
    /// `other` anywhere but a tax-form field (which must hold a tax form).
    pub fn fits(self, field: DocKind) -> bool {
        self == field
            || (field.is_tax_form() && self.is_tax_form())
            || (self == Self::Other && !field.is_tax_form())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    LongText,
    /// Integer cents.
    Money,
    Number,
    SingleSelect {
        options: Vec<String>,
    },
    YesNo,
    /// `YYYY-MM-DD`.
    Date,
    /// An actor in the company.
    Person,
    /// An attachment of this kind, uploaded with `request.upload_document`.
    File {
        doc_kind: DocKind,
    },
    /// A read-only banner. Plain text; links are `https://` only.
    Notice {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        links: Vec<NoticeLink>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoticeLink {
    pub label: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueKind {
    Text,
    Number,
    Bool,
}

impl FieldKind {
    /// What a predicate compares, or None for fields without an answer.
    fn value_kind(&self) -> Option<ValueKind> {
        match self {
            Self::Text | Self::LongText | Self::SingleSelect { .. } | Self::Date | Self::Person => {
                Some(ValueKind::Text)
            }
            Self::Money | Self::Number => Some(ValueKind::Number),
            Self::YesNo => Some(ValueKind::Bool),
            Self::File { .. } | Self::Notice { .. } => None,
        }
    }
}

/// Unknown keys are ignored here (serde can't refuse them alongside the
/// flattened kind); the command's input schema refuses them instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormField {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_when: Option<Predicate>,
    #[serde(flatten)]
    pub kind: FieldKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormSection {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub fields: Vec<FormField>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Eq,
    Neq,
    In,
    Gte,
    Lt,
}

/// A condition on an earlier answer (custom field) or a core field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Predicate {
    pub field: String,
    pub op: Op,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalStep {
    pub id: String,
    pub label: String,
    /// Empty: any Admin or Payment releaser.
    #[serde(default)]
    pub approvers: Vec<String>,
    #[serde(default)]
    pub require: Require,
    /// Requests expecting less skip the step. A request without an amount
    /// doesn't skip it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_amount_cents: Option<Cents>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Predicate>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompleteMode {
    /// The outcome runs as soon as the last approval lands.
    Auto,
    /// An Admin or Payment releaser completes it, adjusting the vendor first.
    #[default]
    Manual,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Complete {
    #[serde(default)]
    pub mode: CompleteMode,
    /// new_vendor: a W-9 or W-8 must be attached before it completes.
    #[serde(default)]
    pub require_w9: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestWorkflowDef {
    /// Whether `expected_amount_cents` is required on submit.
    #[serde(default)]
    pub require_amount: bool,
    #[serde(default)]
    pub sections: Vec<FormSection>,
    pub steps: Vec<ApprovalStep>,
    #[serde(default)]
    pub complete: Complete,
}

// ── Validation ──────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DefError {
    #[error("a request workflow needs at least one approval step")]
    NoSteps,
    #[error("id {0:?} must be 1-40 characters of a-z, 0-9, _ or -")]
    BadId(String),
    #[error("id {0:?} is used twice")]
    DuplicateId(String),
    #[error("field id {0:?} is reserved for a built-in field")]
    ReservedId(String),
    #[error("{0}: a label is 1-120 characters")]
    BadLabel(String),
    #[error(
        "field {0}: a request never asks for bank routing or account details; the vendor enters them through the payee invite"
    )]
    BankField(String),
    #[error("field {0}: a choice needs 1-50 different options")]
    BadOptions(String),
    #[error("field {0}: a notice needs text (at most 2,000 characters)")]
    BadNotice(String),
    #[error("field {0}: notice links must start with https://")]
    BadLink(String),
    #[error("field {0}: a notice or file can't be referred to by a condition")]
    NotComparable(String),
    #[error("{0}: the condition refers to {1:?}, which isn't a built-in field or an earlier field")]
    UnknownRef(String, String),
    #[error("{0}: \"gte\" and \"lt\" compare amounts and numbers only")]
    NotANumber(String),
    #[error("{0}: \"in\" needs a list of values")]
    InNeedsList(String),
    #[error("step {0}: require \"all\" needs a list of approvers")]
    AllWithoutApprovers(String),
    #[error("step {0}: an approver is listed twice")]
    DuplicateApprover(String),
    #[error("step {0}: min_amount_cents can't be negative")]
    NegativeAmount(String),
    #[error(
        "step {0}: its approvers are already needed by an earlier step, and one person gives a request one approval; name someone else"
    )]
    SamePersonTwice(String),
    #[error("require_w9 applies to new-vendor workflows only")]
    W9OnlyForNewVendors,
    #[error("require_w9 needs a file field for a W-9 or W-8, so the requester can attach one")]
    W9NeedsAField,
}

fn valid_id(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn valid_label(s: &str) -> bool {
    let n = s.trim().chars().count();
    (1..=120).contains(&n)
}

pub fn mentions_bank(s: &str) -> bool {
    let s = s.to_ascii_lowercase().replace(['_', '-'], " ");
    BANK_WORDS.iter().any(|w| {
        s.split(|c: char| !c.is_ascii_alphanumeric() && c != ' ')
            .any(|part| part.contains(w))
            && (w.contains(' ') || s.split_whitespace().any(|word| word == *w))
    })
}

impl RequestWorkflowDef {
    /// Every custom field, in form order.
    pub fn fields(&self) -> impl Iterator<Item = &FormField> {
        self.sections.iter().flat_map(|s| s.fields.iter())
    }

    pub fn field(&self, id: &str) -> Option<&FormField> {
        self.fields().find(|f| f.id == id)
    }

    pub fn step(&self, id: &str) -> Option<&ApprovalStep> {
        self.steps.iter().find(|s| s.id == id)
    }

    /// The first file field asking for a W-9 or W-8.
    pub fn tax_form_field(&self) -> Option<&FormField> {
        self.fields()
            .find(|f| matches!(&f.kind, FieldKind::File { doc_kind } if doc_kind.is_tax_form()))
    }

    pub fn validate(&self, outcome: Outcome) -> Result<(), DefError> {
        if self.steps.is_empty() {
            return Err(DefError::NoSteps);
        }
        if self.complete.require_w9 && outcome != Outcome::NewVendor {
            return Err(DefError::W9OnlyForNewVendors);
        }
        if self.complete.require_w9 && self.tax_form_field().is_none() {
            return Err(DefError::W9NeedsAField);
        }
        // What a condition may refer to: core fields, then each field once
        // it has been seen. Referring only backwards rules out cycles.
        let mut known: HashMap<&str, Option<ValueKind>> =
            CORE_REFS.iter().map(|(k, v)| (*k, Some(*v))).collect();
        let mut ids: HashSet<&str> = HashSet::new();
        for section in &self.sections {
            if !valid_id(&section.id) {
                return Err(DefError::BadId(section.id.clone()));
            }
            if !ids.insert(&section.id) {
                return Err(DefError::DuplicateId(section.id.clone()));
            }
            if !valid_label(&section.title) {
                return Err(DefError::BadLabel(section.id.clone()));
            }
            for f in &section.fields {
                if !valid_id(&f.id) {
                    return Err(DefError::BadId(f.id.clone()));
                }
                if RESERVED_IDS.contains(&f.id.as_str()) {
                    return Err(DefError::ReservedId(f.id.clone()));
                }
                if !ids.insert(&f.id) {
                    return Err(DefError::DuplicateId(f.id.clone()));
                }
                if !valid_label(&f.label) {
                    return Err(DefError::BadLabel(f.id.clone()));
                }
                let is_notice = matches!(f.kind, FieldKind::Notice { .. });
                if !is_notice
                    && (mentions_bank(&f.id)
                        || mentions_bank(&f.label)
                        || f.help.as_deref().is_some_and(mentions_bank))
                {
                    return Err(DefError::BankField(f.id.clone()));
                }
                match &f.kind {
                    FieldKind::SingleSelect { options } => {
                        let unique: HashSet<&str> = options.iter().map(|o| o.trim()).collect();
                        if options.is_empty()
                            || options.len() > 50
                            || unique.len() != options.len()
                            || unique.contains("")
                        {
                            return Err(DefError::BadOptions(f.id.clone()));
                        }
                    }
                    FieldKind::Notice { text, links } => {
                        if text.trim().is_empty() || text.chars().count() > 2000 {
                            return Err(DefError::BadNotice(f.id.clone()));
                        }
                        if links
                            .iter()
                            .any(|l| !l.url.starts_with("https://") || l.url.len() <= 8)
                        {
                            return Err(DefError::BadLink(f.id.clone()));
                        }
                    }
                    _ => {}
                }
                if let Some(p) = &f.show_when {
                    check_predicate(&f.id, p, &known)?;
                }
                known.insert(&f.id, f.kind.value_kind());
            }
        }
        let mut step_ids = HashSet::new();
        for step in &self.steps {
            if !valid_id(&step.id) {
                return Err(DefError::BadId(step.id.clone()));
            }
            if !step_ids.insert(&step.id) {
                return Err(DefError::DuplicateId(step.id.clone()));
            }
            if !valid_label(&step.label) {
                return Err(DefError::BadLabel(step.id.clone()));
            }
            if step.require == Require::All && step.approvers.is_empty() {
                return Err(DefError::AllWithoutApprovers(step.id.clone()));
            }
            if step.approvers.iter().collect::<HashSet<_>>().len() != step.approvers.len() {
                return Err(DefError::DuplicateApprover(step.id.clone()));
            }
            if step.min_amount_cents.is_some_and(|c| c < 0) {
                return Err(DefError::NegativeAmount(step.id.clone()));
            }
            if let Some(p) = &step.when {
                check_predicate(&step.id, p, &known)?;
            }
        }
        let slots: Vec<Slot> = self
            .steps
            .iter()
            .flat_map(|s| slots_of(&s.id, &s.approvers, s.require))
            .collect();
        if let Some(step) = first_unfilled(&slots, &HashSet::new()) {
            return Err(DefError::SamePersonTwice(step.to_owned()));
        }
        Ok(())
    }

    /// Every person a step names, for checking they exist.
    pub fn named_people(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self
            .steps
            .iter()
            .flat_map(|s| s.approvers.iter().map(String::as_str))
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

fn check_predicate(
    owner: &str,
    p: &Predicate,
    known: &HashMap<&str, Option<ValueKind>>,
) -> Result<(), DefError> {
    let Some(kind) = known.get(p.field.as_str()) else {
        return Err(DefError::UnknownRef(owner.to_owned(), p.field.clone()));
    };
    let Some(kind) = kind else {
        return Err(DefError::NotComparable(p.field.clone()));
    };
    match p.op {
        Op::Gte | Op::Lt => {
            if *kind != ValueKind::Number || !p.value.is_number() {
                return Err(DefError::NotANumber(owner.to_owned()));
            }
        }
        Op::In => {
            if !p.value.as_array().is_some_and(|a| !a.is_empty()) {
                return Err(DefError::InNeedsList(owner.to_owned()));
            }
        }
        Op::Eq | Op::Neq => {}
    }
    Ok(())
}

// ── Answers, visibility and submission checks ───────────────────────────────

/// Custom answers: field id → value.
pub type Answers = serde_json::Map<String, Value>;

fn lookup(core: &Core, answers: &Answers, field: &str) -> Option<Value> {
    if CORE_REFS.iter().any(|(k, _)| *k == field) {
        return core.value(field);
    }
    answers
        .get(field)
        .filter(|v| !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty()))
        .cloned()
}

fn same(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

impl Predicate {
    /// Whether the condition holds. An unanswered field equals nothing, so
    /// `eq`, `in`, `gte` and `lt` are false and `neq` is true.
    pub fn holds(&self, core: &Core, answers: &Answers) -> bool {
        let v = lookup(core, answers, &self.field);
        match self.op {
            Op::Eq => v.is_some_and(|v| same(&v, &self.value)),
            Op::Neq => !v.is_some_and(|v| same(&v, &self.value)),
            Op::In => v.is_some_and(|v| {
                self.value
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| same(&v, x)))
            }),
            Op::Gte => match (v.and_then(|v| v.as_f64()), self.value.as_f64()) {
                (Some(x), Some(y)) => x >= y,
                _ => false,
            },
            Op::Lt => match (v.and_then(|v| v.as_f64()), self.value.as_f64()) {
                (Some(x), Some(y)) => x < y,
                _ => false,
            },
        }
    }
}

/// The custom fields shown for these answers. A field whose condition refers
/// to a hidden field is hidden too.
pub fn visible_fields<'a>(
    def: &'a RequestWorkflowDef,
    core: &Core,
    answers: &Answers,
) -> HashSet<&'a str> {
    let mut shown: HashSet<&str> = HashSet::new();
    for f in def.fields() {
        let ok = match &f.show_when {
            None => true,
            Some(p) => {
                let refers_to_custom = def.field(&p.field).is_some();
                (!refers_to_custom || shown.contains(p.field.as_str())) && p.holds(core, answers)
            }
        };
        if ok {
            shown.insert(&f.id);
        }
    }
    shown
}

/// An attachment on a request, as checks see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Attached {
    pub field_id: Option<String>,
    pub kind: DocKind,
}

/// One thing keeping a request from being submitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub field: String,
    pub message: String,
}

fn problem(field: &str, message: impl Into<String>) -> Problem {
    Problem {
        field: field.to_owned(),
        message: message.into(),
    }
}

fn plausible_email(s: &str) -> bool {
    let s = s.trim();
    match s.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && !s.contains(char::is_whitespace)
        }
        None => false,
    }
}

/// Checks the shape of every answer given, whether or not the request is
/// being submitted: a draft may be incomplete, but never malformed.
pub fn check_answers(def: &RequestWorkflowDef, core: &Core, answers: &Answers) -> Vec<Problem> {
    let mut out = Vec::new();
    for (id, v) in answers {
        let Some(f) = def.field(id) else {
            out.push(problem(id, "isn't a field of this form"));
            continue;
        };
        if v.is_null() {
            continue;
        }
        let ok = match &f.kind {
            FieldKind::Text => v.as_str().is_some_and(|s| s.chars().count() <= 500),
            FieldKind::LongText => v.as_str().is_some_and(|s| s.chars().count() <= 10_000),
            FieldKind::Money => v.as_i64().is_some_and(|c| c >= 0),
            FieldKind::Number => v.is_number(),
            FieldKind::SingleSelect { options } => v
                .as_str()
                .is_some_and(|s| s.is_empty() || options.iter().any(|o| o == s)),
            FieldKind::YesNo => v.is_boolean(),
            FieldKind::Date => v
                .as_str()
                .is_some_and(|s| s.is_empty() || NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()),
            FieldKind::Person => v.as_str().is_some_and(|s| s.len() <= 100),
            FieldKind::File { .. } | FieldKind::Notice { .. } => false,
        };
        if !ok {
            out.push(problem(
                id,
                match &f.kind {
                    FieldKind::Text => "is text of at most 500 characters".to_owned(),
                    FieldKind::LongText => "is text of at most 10,000 characters".to_owned(),
                    FieldKind::Money => "is an amount in cents, 0 or more".to_owned(),
                    FieldKind::Number => "is a number".to_owned(),
                    FieldKind::SingleSelect { options } => {
                        format!("is one of: {}", options.join(", "))
                    }
                    FieldKind::YesNo => "is yes or no (true or false)".to_owned(),
                    FieldKind::Date => "is a date, YYYY-MM-DD".to_owned(),
                    FieldKind::Person => "is a person's actor name".to_owned(),
                    FieldKind::File { .. } => "takes an upload, not an answer".to_owned(),
                    FieldKind::Notice { .. } => "is a notice and takes no answer".to_owned(),
                },
            ));
        }
    }
    if let Some(c) = core.expected_amount_cents
        && c < 0
    {
        out.push(problem("expected_amount_cents", "can't be negative"));
    }
    if let Some(t) = core.terms_days
        && !(0..=365).contains(&t)
    {
        out.push(problem("terms_days", "is 0 to 365 days"));
    }
    if let Some(e) = core.email.as_deref()
        && !e.trim().is_empty()
        && !plausible_email(e)
    {
        out.push(problem("email", "isn't an email address"));
    }
    for (field, value, max) in [
        ("purpose", &core.purpose, 500),
        ("vendor_name", &core.vendor_name, 200),
        ("phone", &core.phone, 40),
        ("website", &core.website, 300),
        ("account_number", &core.account_number, 60),
    ] {
        if value.as_deref().is_some_and(|v| v.chars().count() > max) {
            out.push(problem(field, format!("is at most {max} characters")));
        }
    }
    out
}

fn blank(s: &Option<String>) -> bool {
    s.as_deref().is_none_or(|s| s.trim().is_empty())
}

/// Everything required before a request can be submitted, beyond
/// [`check_answers`]: core fields for the outcome, required visible fields,
/// and required uploads. Hidden fields are never required.
pub fn check_submission(
    def: &RequestWorkflowDef,
    outcome: Outcome,
    core: &Core,
    answers: &Answers,
    attached: &[Attached],
) -> Vec<Problem> {
    let mut out = check_answers(def, core, answers);
    if blank(&core.purpose) {
        out.push(problem("purpose", "say what this is for"));
    }
    if def.require_amount && core.expected_amount_cents.is_none() {
        out.push(problem(
            "expected_amount_cents",
            "enter the expected amount",
        ));
    }
    if core.spend_kind.is_none() {
        out.push(problem("spend_kind", "choose one-time or recurring"));
    }
    match outcome {
        Outcome::NewVendor => {
            if blank(&core.vendor_name) {
                out.push(problem("vendor_name", "enter the vendor's name"));
            }
            if blank(&core.email) {
                out.push(problem("email", "enter the vendor's billing email"));
            }
            if core.vendor_id.is_some() {
                out.push(problem(
                    "vendor_id",
                    "a new-vendor request doesn't pick a vendor",
                ));
            }
        }
        Outcome::ExistingVendor => {
            if core.vendor_id.is_none() {
                out.push(problem("vendor_id", "choose the vendor"));
            }
        }
    }
    let shown = visible_fields(def, core, answers);
    for f in def.fields() {
        if !f.required || !shown.contains(f.id.as_str()) {
            continue;
        }
        let missing = match &f.kind {
            FieldKind::Notice { .. } => false,
            FieldKind::File { .. } => !attached
                .iter()
                .any(|a| a.field_id.as_deref() == Some(f.id.as_str())),
            _ => lookup(core, answers, &f.id).is_none(),
        };
        if missing {
            out.push(problem(
                &f.id,
                match f.kind {
                    FieldKind::File { .. } => "attach a file",
                    _ => "this is required",
                },
            ));
        }
    }
    // Completion will need it: ask now, not after every step is approved.
    if completion_problem(def, outcome, attached).is_some()
        && let Some(f) = def.tax_form_field()
        && !out.iter().any(|p| p.field == f.id)
    {
        out.push(problem(&f.id, "attach the vendor's W-9 or W-8"));
    }
    out
}

/// Whether the request has what completion needs, beyond its approvals.
pub fn completion_problem(
    def: &RequestWorkflowDef,
    outcome: Outcome,
    attached: &[Attached],
) -> Option<&'static str> {
    (outcome == Outcome::NewVendor
        && def.complete.require_w9
        && !attached.iter().any(|a| a.kind.is_tax_form()))
    .then_some("this workflow needs a W-9 or W-8 attached before the vendor is created")
}

// ── Evaluation ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestApproval {
    pub step_id: String,
    pub actor: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StepState {
    Done {
        at: DateTime<Utc>,
        by: Vec<String>,
    },
    Skipped {
        reason: String,
    },
    /// The step the request is on now.
    Active,
    /// After the active step.
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepProgress {
    pub id: String,
    pub label: String,
    pub describe: String,
    #[serde(flatten)]
    pub state: StepState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub steps: Vec<StepProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_step: Option<String>,
    /// For an "all of" step, who hasn't signed yet; for "any of", the named
    /// approvers; empty when any Admin or Payment releaser may.
    pub waiting_on: Vec<String>,
    /// Every step is done or skipped.
    pub approved: bool,
}

impl ApprovalStep {
    pub fn describe(&self) -> String {
        let who = match (self.approvers.is_empty(), self.require) {
            (true, _) => "any Admin or Payment releaser".to_owned(),
            (false, Require::Any) if self.approvers.len() == 1 => self.approvers[0].clone(),
            (false, Require::Any) => format!("any of {}", self.approvers.join(", ")),
            (false, Require::All) => format!("all of {}", self.approvers.join(", ")),
        };
        let mut conds = Vec::new();
        if let Some(c) = self.min_amount_cents {
            conds.push(format!("from {}", dollars(c)));
        }
        if self.when.is_some() {
            conds.push("when its condition holds".to_owned());
        }
        if conds.is_empty() {
            who
        } else {
            format!("{who} ({})", conds.join(", "))
        }
    }

    /// Why this step doesn't apply to these answers, if it doesn't.
    pub fn skip_reason(&self, core: &Core, answers: &Answers) -> Option<String> {
        if let (Some(min), Some(amount)) = (self.min_amount_cents, core.expected_amount_cents)
            && amount < min
        {
            return Some(format!("under {}", dollars(min)));
        }
        if let Some(p) = &self.when
            && !p.holds(core, answers)
        {
            return Some("its condition doesn't apply".to_owned());
        }
        None
    }
}

/// Where a request stands in its workflow. `approvals` are those given on
/// the request's current revision only: a resubmitted request starts over.
/// The definition must be valid.
pub fn evaluate(
    def: &RequestWorkflowDef,
    core: &Core,
    answers: &Answers,
    approvals: &[RequestApproval],
) -> Progress {
    let mut steps = Vec::with_capacity(def.steps.len());
    let mut active: Option<(String, Vec<String>)> = None;
    for step in &def.steps {
        let progress = |state| StepProgress {
            id: step.id.clone(),
            label: step.label.clone(),
            describe: step.describe(),
            state,
        };
        if active.is_some() {
            steps.push(progress(match step.skip_reason(core, answers) {
                Some(reason) => StepState::Skipped { reason },
                None => StepState::Pending,
            }));
            continue;
        }
        if let Some(reason) = step.skip_reason(core, answers) {
            steps.push(progress(StepState::Skipped { reason }));
            continue;
        }
        let mine: Vec<&RequestApproval> = approvals
            .iter()
            .filter(|a| {
                a.step_id == step.id
                    && (step.approvers.is_empty() || step.approvers.contains(&a.actor))
            })
            .collect();
        let done = match step.require {
            Require::Any => mine
                .iter()
                .min_by_key(|a| a.at)
                .map(|a| (a.at, vec![a.actor.clone()])),
            Require::All => step
                .approvers
                .iter()
                .map(|who| mine.iter().find(|a| &a.actor == who).map(|a| a.at))
                .collect::<Option<Vec<_>>>()
                .map(|ats| {
                    (
                        ats.into_iter().max().expect("all of names someone"),
                        step.approvers.clone(),
                    )
                }),
        };
        match done {
            Some((at, by)) => steps.push(progress(StepState::Done { at, by })),
            None => {
                let waiting_on = match step.require {
                    Require::Any => step.approvers.clone(),
                    Require::All => step
                        .approvers
                        .iter()
                        .filter(|who| !mine.iter().any(|a| &a.actor == *who))
                        .cloned()
                        .collect(),
                };
                active = Some((step.id.clone(), waiting_on));
                steps.push(progress(StepState::Active));
            }
        }
    }
    let approved = active.is_none();
    let (active_step, waiting_on) = match active {
        Some((id, w)) => (Some(id), w),
        None => (None, vec![]),
    };
    Progress {
        steps,
        active_step,
        waiting_on,
        approved,
    }
}

// ── Who may act on the active step ──────────────────────────────────────────

/// What is known about a submitted request, for deciding who may act.
#[derive(Debug, Clone)]
pub struct Context<'a> {
    pub def: &'a RequestWorkflowDef,
    pub core: &'a Core,
    pub answers: &'a Answers,
    /// Approvals on the current revision.
    pub approvals: &'a [RequestApproval],
    /// Who asked for it and who owns it: neither reviews it.
    pub requesters: &'a [String],
    /// Who may act on a step that names nobody: the company's Admins and
    /// Payment releasers.
    pub open_pool: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum Refusal {
    NotAPerson,
    NotOpen,
    NotAnApprover,
    Requested,
    AlreadyApprovedStep,
    AlreadyApprovedRequest { step_id: String },
    LastApprover { later_step_id: String },
}

impl Turn {
    /// Whether `who` reviews this step at all: may send it back or decline
    /// it. Having approved an earlier step, or being needed later, keeps
    /// someone from approving here but not from sending it back.
    pub fn may_review(&self) -> bool {
        !matches!(
            self.refusal,
            Some(
                Refusal::NotAPerson
                    | Refusal::NotOpen
                    | Refusal::NotAnApprover
                    | Refusal::Requested
            )
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Turn {
    pub step_id: String,
    pub can_act: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Refusal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Who else may act on this step now.
    pub others: Vec<String>,
}

impl<'a> Context<'a> {
    /// The people who may act on `step`, before the duty rules.
    fn eligible<'s>(&'s self, step: &'s ApprovalStep) -> Vec<&'s str> {
        if step.approvers.is_empty() {
            self.open_pool.iter().map(String::as_str).collect()
        } else {
            step.approvers.iter().map(String::as_str).collect()
        }
    }

    /// On a step that names nobody, whoever asked for the request may
    /// review it only when nobody else in the open pool still could (an
    /// Admin alone with Vendor owners, say), or nothing would ever finish.
    /// A step that names people never falls back to the requester.
    fn self_review(&self, step: &ApprovalStep) -> bool {
        step.approvers.is_empty()
            && !self.open_pool.iter().any(|p| {
                !self.requesters.contains(p)
                    && !self
                        .approvals
                        .iter()
                        .any(|a| a.actor == *p && a.step_id != step.id)
            })
    }

    fn excluded(&self, step: &ApprovalStep) -> HashSet<&'a str> {
        let mut out: HashSet<&str> = self
            .approvals
            .iter()
            .filter(|a| a.step_id != step.id)
            .map(|a| a.actor.as_str())
            .collect();
        if !self.self_review(step) {
            out.extend(self.requesters.iter().map(String::as_str));
        }
        out
    }
}

/// Whether `who` may approve, send back or decline the step the request is
/// on now. None when no step is active (every step done).
pub fn turn(cx: &Context, who: &str, is_person: bool) -> Option<Turn> {
    let progress = evaluate(cx.def, cx.core, cx.answers, cx.approvals);
    let step_id = progress.active_step?;
    let index = cx.def.steps.iter().position(|s| s.id == step_id)?;
    let step = &cx.def.steps[index];
    let excluded = cx.excluded(step);
    let pool: Vec<&str> = match step.require {
        Require::All if !step.approvers.is_empty() => {
            progress.waiting_on.iter().map(String::as_str).collect()
        }
        _ => cx.eligible(step),
    };
    let others: Vec<String> = pool
        .into_iter()
        .filter(|p| *p != who && !excluded.contains(p))
        .map(str::to_owned)
        .collect();

    let refusal = (|| {
        if !is_person {
            return Some(Refusal::NotAPerson);
        }
        if !cx.eligible(step).contains(&who) {
            return Some(if step.approvers.is_empty() {
                Refusal::NotOpen
            } else {
                Refusal::NotAnApprover
            });
        }
        if let Some(a) = cx.approvals.iter().find(|a| a.actor == who) {
            return Some(if a.step_id == step.id {
                Refusal::AlreadyApprovedStep
            } else {
                Refusal::AlreadyApprovedRequest {
                    step_id: a.step_id.clone(),
                }
            });
        }
        if !cx.self_review(step) && cx.requesters.iter().any(|r| r == who) {
            return Some(Refusal::Requested);
        }
        // Would approving here leave a later step with nobody? Only refuse
        // when it is this approval that does it.
        let mut slots: Vec<Slot> = Vec::new();
        if step.require == Require::All {
            slots.extend(
                progress
                    .waiting_on
                    .iter()
                    .filter(|w| *w != who)
                    .map(|w| Slot {
                        step_id: &step.id,
                        candidates: vec![w.as_str()],
                    }),
            );
        }
        for later in &cx.def.steps[index + 1..] {
            if later.skip_reason(cx.core, cx.answers).is_none() {
                slots.extend(slots_of(&later.id, &later.approvers, later.require));
            }
        }
        if first_unfilled(&slots, &excluded).is_some() {
            return None;
        }
        let mut without_me = excluded.clone();
        without_me.insert(who);
        first_unfilled(&slots, &without_me).map(|s| Refusal::LastApprover {
            later_step_id: s.to_owned(),
        })
    })();
    let message = refusal.as_ref().map(|r| {
        let why = match r {
            Refusal::NotAPerson => "only a person can review a request".to_owned(),
            Refusal::NotOpen => format!(
                "step \"{}\" is for an Admin or Payment releaser",
                step.label
            ),
            Refusal::NotAnApprover => format!(
                "you aren't named on step \"{}\"; it needs {}",
                step.label,
                step.approvers.join(" or ")
            ),
            Refusal::Requested => {
                "you asked for or own this request, so someone else reviews it".to_owned()
            }
            Refusal::AlreadyApprovedStep => format!("you already approved \"{}\"", step.label),
            Refusal::AlreadyApprovedRequest { step_id } => format!(
                "you already approved this request at step {step_id}, and one person gives a request one approval"
            ),
            Refusal::LastApprover { later_step_id } => format!(
                "step {later_step_id} needs you later, and one person gives a request one approval, so someone else approves \"{}\"",
                step.label
            ),
        };
        let rest = if others.is_empty() {
            "Nobody else can act on this step: decline the request, or change the workflow and start a new one.".to_owned()
        } else {
            format!("It's waiting on {}.", others.join(", "))
        };
        format!("{}{}. {rest}", why[..1].to_uppercase(), &why[1..])
    });
    Some(Turn {
        step_id,
        can_act: refusal.is_none(),
        refusal,
        message,
        others,
    })
}

// ── Duplicate vendors ───────────────────────────────────────────────────────

/// An existing vendor, as the duplicate check sees it.
#[derive(Debug, Clone)]
pub struct KnownVendor<'a> {
    pub name: &'a str,
    pub email: Option<&'a str>,
    pub account_numbers: &'a [String],
}

fn account_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// What makes `known` look like the vendor a new-vendor request asks for:
/// `name` (same name, ignoring case, punctuation and legal suffix),
/// `email_domain` (same business domain) or `account_number`. Empty when
/// nothing matches.
pub fn duplicate_reasons(core: &Core, known: &KnownVendor) -> Vec<&'static str> {
    use crate::extraction::{business_domain, name_key};
    let mut out = Vec::new();
    if let Some(name) = core.vendor_name.as_deref() {
        let key = name_key(name);
        if !key.is_empty() && key == name_key(known.name) {
            out.push("name");
        }
    }
    if let (Some(mine), Some(theirs)) = (
        core.email.as_deref().and_then(business_domain),
        known.email.and_then(business_domain),
    ) && mine == theirs
    {
        out.push("email_domain");
    }
    if let Some(acct) = core.account_number.as_deref().map(account_key)
        && !acct.is_empty()
        && known.account_numbers.iter().any(|a| account_key(a) == acct)
    {
        out.push("account_number");
    }
    out
}

// ── Starter template ────────────────────────────────────────────────────────

/// "Start from New Vendor template": core vendor and spend details, a W-9
/// upload, an NDA question with a notice, a Finance step, and an example
/// step that only applies from $10,000.
pub fn new_vendor_template() -> RequestWorkflowDef {
    serde_json::from_value(serde_json::json!({
        "require_amount": true,
        "sections": [
            {
                "id": "documents",
                "title": "Documents",
                "fields": [
                    {"id": "w9", "label": "W-9 (or W-8 for a foreign vendor)", "type": "file",
                     "doc_kind": "w9", "required": true},
                    {"id": "contract", "label": "Order form, SOW or contract", "type": "file",
                     "doc_kind": "contract"}
                ]
            },
            {
                "id": "data",
                "title": "Data and security",
                "fields": [
                    {"id": "confidential_data", "label": "Will this vendor handle confidential data?",
                     "type": "yes_no", "required": true},
                    {"id": "nda_notice", "label": "NDA", "type": "notice",
                     "text": "Vendors that handle confidential data need a signed NDA before they start. Attach it with the contract.",
                     "show_when": {"field": "confidential_data", "op": "eq", "value": true}}
                ]
            }
        ],
        "steps": [
            {"id": "finance", "label": "Finance"},
            {"id": "large_spend", "label": "Large spend review",
             "min_amount_cents": 1_000_000}
        ],
        "complete": {"mode": "manual", "require_w9": true}
    }))
    .expect("the template is a valid definition")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn def(v: Value) -> RequestWorkflowDef {
        serde_json::from_value(v).unwrap()
    }

    fn at(s: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + s, 0).unwrap()
    }

    fn approval(step: &str, who: &str, s: i64) -> RequestApproval {
        RequestApproval {
            step_id: step.into(),
            actor: who.into(),
            at: at(s),
        }
    }

    fn answers(v: Value) -> Answers {
        v.as_object().unwrap().clone()
    }

    fn core(v: Value) -> Core {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn the_template_is_valid() {
        let t = new_vendor_template();
        assert_eq!(t.validate(Outcome::NewVendor), Ok(()));
        assert_eq!(
            t.validate(Outcome::ExistingVendor),
            Err(DefError::W9OnlyForNewVendors)
        );
    }

    #[test]
    fn validation_refuses_bad_ids_duplicates_and_reserved_names() {
        let base = |fields: Value| {
            def(
                json!({"sections": [{"id": "s", "title": "S", "fields": fields}],
                       "steps": [{"id": "fin", "label": "Finance"}]}),
            )
        };
        assert_eq!(
            base(json!([{"id": "Bad Id", "label": "x", "type": "text"}]))
                .validate(Outcome::NewVendor),
            Err(DefError::BadId("Bad Id".into()))
        );
        assert_eq!(
            base(json!([{"id": "a", "label": "x", "type": "text"},
                        {"id": "a", "label": "y", "type": "text"}]))
            .validate(Outcome::NewVendor),
            Err(DefError::DuplicateId("a".into()))
        );
        assert_eq!(
            base(json!([{"id": "vendor_name", "label": "x", "type": "text"}]))
                .validate(Outcome::NewVendor),
            Err(DefError::ReservedId("vendor_name".into()))
        );
        assert_eq!(
            def(json!({"steps": []})).validate(Outcome::NewVendor),
            Err(DefError::NoSteps)
        );
    }

    #[test]
    fn a_request_never_asks_for_bank_details() {
        for (id, label) in [
            ("routing_number", "Routing"),
            ("bank", "Bank account number"),
            ("x", "IBAN"),
            ("swift_code", "Code"),
        ] {
            let d = def(json!({
                "sections": [{"id": "s", "title": "S",
                              "fields": [{"id": id, "label": label, "type": "text"}]}],
                "steps": [{"id": "fin", "label": "Finance"}]
            }));
            assert_eq!(
                d.validate(Outcome::NewVendor),
                Err(DefError::BankField(id.into())),
                "{id} / {label}"
            );
        }
        // Ordinary words that merely contain the letters are fine.
        let d = def(json!({
            "sections": [{"id": "s", "title": "S", "fields": [
                {"id": "database", "label": "Database vendor?", "type": "yes_no"},
                {"id": "fabric", "label": "Fabric supplier", "type": "text"}
            ]}],
            "steps": [{"id": "fin", "label": "Finance"}]
        }));
        assert_eq!(d.validate(Outcome::NewVendor), Ok(()));
        // And core fields refuse unknown keys outright.
        assert!(serde_json::from_value::<Core>(json!({"routing_number": "021000021"})).is_err());
    }

    #[test]
    fn conditions_refer_only_backwards_to_comparable_fields() {
        let forward = def(json!({
            "sections": [{"id": "s", "title": "S", "fields": [
                {"id": "a", "label": "A", "type": "text",
                 "show_when": {"field": "b", "op": "eq", "value": true}},
                {"id": "b", "label": "B", "type": "yes_no"}
            ]}],
            "steps": [{"id": "fin", "label": "Finance"}]
        }));
        assert_eq!(
            forward.validate(Outcome::NewVendor),
            Err(DefError::UnknownRef("a".into(), "b".into()))
        );
        let selfref = def(json!({
            "sections": [{"id": "s", "title": "S", "fields": [
                {"id": "a", "label": "A", "type": "yes_no",
                 "show_when": {"field": "a", "op": "eq", "value": true}}
            ]}],
            "steps": [{"id": "fin", "label": "Finance"}]
        }));
        assert!(matches!(
            selfref.validate(Outcome::NewVendor),
            Err(DefError::UnknownRef(..))
        ));
        let on_file = def(json!({
            "sections": [{"id": "s", "title": "S", "fields": [
                {"id": "f", "label": "F", "type": "file", "doc_kind": "sow"}
            ]}],
            "steps": [{"id": "fin", "label": "Finance",
                       "when": {"field": "f", "op": "eq", "value": 1}}]
        }));
        assert_eq!(
            on_file.validate(Outcome::NewVendor),
            Err(DefError::NotComparable("f".into()))
        );
        let gte_text = def(json!({
            "steps": [{"id": "fin", "label": "Finance",
                       "when": {"field": "vendor_name", "op": "gte", "value": 5}}]
        }));
        assert_eq!(
            gte_text.validate(Outcome::NewVendor),
            Err(DefError::NotANumber("fin".into()))
        );
        let steps_see_every_field = def(json!({
            "sections": [{"id": "s", "title": "S", "fields": [
                {"id": "region", "label": "Region", "type": "single_select", "options": ["US", "EU"]}
            ]}],
            "steps": [{"id": "gdpr", "label": "Privacy",
                       "when": {"field": "region", "op": "in", "value": ["EU"]}}]
        }));
        assert_eq!(steps_see_every_field.validate(Outcome::NewVendor), Ok(()));
    }

    #[test]
    fn notices_link_only_to_https() {
        let d = def(json!({
            "sections": [{"id": "s", "title": "S", "fields": [
                {"id": "n", "label": "N", "type": "notice", "text": "Read the policy",
                 "links": [{"label": "Policy", "url": "http://example.com"}]}
            ]}],
            "steps": [{"id": "fin", "label": "Finance"}]
        }));
        assert_eq!(
            d.validate(Outcome::NewVendor),
            Err(DefError::BadLink("n".into()))
        );
    }

    #[test]
    fn steps_must_be_fillable_by_different_people() {
        let d = def(json!({"steps": [
            {"id": "a", "label": "A", "approvers": ["ann"]},
            {"id": "b", "label": "B", "approvers": ["ann"]}
        ]}));
        assert_eq!(
            d.validate(Outcome::NewVendor),
            Err(DefError::SamePersonTwice("b".into()))
        );
    }

    #[test]
    fn hidden_fields_are_not_required_and_chain() {
        let d = def(json!({
            "sections": [{"id": "s", "title": "S", "fields": [
                {"id": "nda", "label": "Confidential?", "type": "yes_no", "required": true},
                {"id": "kind", "label": "What data", "type": "single_select",
                 "options": ["PII", "Financial"], "required": true,
                 "show_when": {"field": "nda", "op": "eq", "value": true}},
                {"id": "dpa", "label": "DPA", "type": "file", "doc_kind": "contract",
                 "required": true,
                 "show_when": {"field": "kind", "op": "eq", "value": "PII"}}
            ]}],
            "steps": [{"id": "fin", "label": "Finance"}]
        }));
        d.validate(Outcome::NewVendor).unwrap();
        let c = core(json!({"purpose": "Design work", "spend_kind": "one_time",
                            "vendor_name": "Acme", "email": "ap@acme.com"}));

        let a = answers(json!({"nda": false, "kind": "PII"}));
        // nda is false, so kind is hidden, and dpa (which hangs on kind) too.
        assert_eq!(visible_fields(&d, &c, &a), HashSet::from(["nda"]));
        assert_eq!(
            check_submission(&d, Outcome::NewVendor, &c, &a, &[]),
            vec![]
        );

        let a = answers(json!({"nda": true, "kind": "PII"}));
        let p = check_submission(&d, Outcome::NewVendor, &c, &a, &[]);
        assert_eq!(
            p.iter().map(|p| p.field.as_str()).collect::<Vec<_>>(),
            ["dpa"]
        );
        let attached = [Attached {
            field_id: Some("dpa".into()),
            kind: DocKind::Contract,
        }];
        assert_eq!(
            check_submission(&d, Outcome::NewVendor, &c, &a, &attached),
            vec![]
        );
    }

    #[test]
    fn submission_needs_the_core_fields_for_its_outcome() {
        let d = def(json!({"require_amount": true, "steps": [{"id": "fin", "label": "Finance"}]}));
        let fields = |o, c: Value| {
            check_submission(&d, o, &core(c), &Answers::new(), &[])
                .into_iter()
                .map(|p| p.field)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            fields(Outcome::NewVendor, json!({})),
            [
                "purpose",
                "expected_amount_cents",
                "spend_kind",
                "vendor_name",
                "email"
            ]
        );
        assert_eq!(
            fields(
                Outcome::ExistingVendor,
                json!({"purpose": "Renewal", "expected_amount_cents": 100, "spend_kind": "recurring"})
            ),
            ["vendor_id"]
        );
        assert_eq!(
            fields(
                Outcome::NewVendor,
                json!({"purpose": "x", "expected_amount_cents": 1, "spend_kind": "one_time",
                       "vendor_name": "Acme", "email": "not an email"})
            ),
            ["email"]
        );
    }

    #[test]
    fn answers_are_checked_by_type() {
        let d = def(json!({
            "sections": [{"id": "s", "title": "S", "fields": [
                {"id": "m", "label": "M", "type": "money"},
                {"id": "c", "label": "C", "type": "single_select", "options": ["a", "b"]},
                {"id": "d", "label": "D", "type": "date"},
                {"id": "f", "label": "F", "type": "file", "doc_kind": "sow"}
            ]}],
            "steps": [{"id": "fin", "label": "Finance"}]
        }));
        let p = check_answers(
            &d,
            &Core::default(),
            &answers(json!({"m": -1, "c": "z", "d": "12/01/2026", "f": "x", "nope": 1})),
        );
        let mut fields: Vec<_> = p.into_iter().map(|p| p.field).collect();
        fields.sort();
        assert_eq!(fields, ["c", "d", "f", "m", "nope"]);
        assert!(
            check_answers(
                &d,
                &Core::default(),
                &answers(json!({"m": 500, "c": "a", "d": "2026-12-01"}))
            )
            .is_empty()
        );
    }

    fn two_step() -> RequestWorkflowDef {
        def(json!({
            "sections": [{"id": "s", "title": "S", "fields": [
                {"id": "confidential", "label": "Confidential?", "type": "yes_no"}
            ]}],
            "steps": [
                {"id": "security", "label": "Security review", "approvers": ["sam"],
                 "when": {"field": "confidential", "op": "eq", "value": true}},
                {"id": "finance", "label": "Finance"},
                {"id": "cfo", "label": "CFO", "approvers": ["cora"], "min_amount_cents": 1_000_000}
            ]
        }))
    }

    #[test]
    fn evaluate_skips_steps_by_amount_and_condition() {
        let d = two_step();
        d.validate(Outcome::NewVendor).unwrap();
        let c = core(json!({"expected_amount_cents": 50_000}));
        let p = evaluate(&d, &c, &answers(json!({"confidential": false})), &[]);
        assert_eq!(p.active_step.as_deref(), Some("finance"));
        assert!(matches!(p.steps[0].state, StepState::Skipped { .. }));
        assert!(matches!(p.steps[2].state, StepState::Skipped { .. }));
        assert!(p.waiting_on.is_empty());

        let p = evaluate(&d, &c, &answers(json!({"confidential": true})), &[]);
        assert_eq!(p.active_step.as_deref(), Some("security"));
        assert_eq!(p.waiting_on, ["sam"]);
        assert_eq!(p.steps[1].state, StepState::Pending);

        // An unknown amount doesn't skip a threshold step.
        let p = evaluate(&d, &Core::default(), &Answers::new(), &[]);
        assert_eq!(p.steps[2].state, StepState::Pending);
    }

    #[test]
    fn evaluate_counts_only_the_right_approvals() {
        let d = two_step();
        let c = core(json!({"expected_amount_cents": 2_000_000}));
        let a = answers(json!({"confidential": true}));
        let approvals = [
            approval("security", "mallory", 1), // not named: doesn't count
            approval("finance", "fran", 2),     // early: doesn't count yet
        ];
        let p = evaluate(&d, &c, &a, &approvals);
        assert_eq!(p.active_step.as_deref(), Some("security"));

        let approvals = [
            approval("security", "sam", 1),
            approval("finance", "fran", 2),
            approval("cora_typo", "cora", 3),
        ];
        let p = evaluate(&d, &c, &a, &approvals);
        assert_eq!(p.active_step.as_deref(), Some("cfo"));
        assert_eq!(
            p.steps[1].state,
            StepState::Done {
                at: at(2),
                by: vec!["fran".into()]
            }
        );

        let mut all = approvals.to_vec();
        all.push(approval("cfo", "cora", 4));
        let p = evaluate(&d, &c, &a, &all);
        assert!(p.approved);
        assert_eq!(p.active_step, None);
    }

    #[test]
    fn all_of_waits_for_everyone() {
        let d = def(json!({"steps": [
            {"id": "legal", "label": "Legal", "approvers": ["lee", "lou"], "require": "all"}
        ]}));
        let p = evaluate(
            &d,
            &Core::default(),
            &Answers::new(),
            &[approval("legal", "lee", 1)],
        );
        assert_eq!(p.waiting_on, ["lou"]);
        let p = evaluate(
            &d,
            &Core::default(),
            &Answers::new(),
            &[approval("legal", "lee", 1), approval("legal", "lou", 2)],
        );
        assert!(p.approved);
    }

    struct Req {
        def: RequestWorkflowDef,
        core: Core,
        answers: Answers,
        approvals: Vec<RequestApproval>,
        requesters: Vec<String>,
        pool: Vec<String>,
    }

    impl Req {
        fn new(def: RequestWorkflowDef) -> Self {
            Self {
                def,
                core: Core::default(),
                answers: Answers::new(),
                approvals: vec![],
                requesters: vec!["rita".into()],
                pool: vec!["ann".into(), "fran".into(), "rita".into()],
            }
        }
        fn turn(&self, who: &str) -> Option<Turn> {
            turn(
                &Context {
                    def: &self.def,
                    core: &self.core,
                    answers: &self.answers,
                    approvals: &self.approvals,
                    requesters: &self.requesters,
                    open_pool: &self.pool,
                },
                who,
                true,
            )
        }
    }

    #[test]
    fn the_requester_never_reviews_their_own_request_unless_alone() {
        let mut r = Req::new(def(json!({"steps": [{"id": "fin", "label": "Finance"}]})));
        let t = r.turn("rita").unwrap();
        assert_eq!(t.refusal, Some(Refusal::Requested));
        assert_eq!(t.others, ["ann", "fran"]);
        assert!(r.turn("ann").unwrap().can_act);
        // The only Admin, with Vendor owners who aren't in the open pool.
        r.pool = vec!["rita".into()];
        assert!(r.turn("rita").unwrap().can_act);
    }

    #[test]
    fn the_requester_reviews_an_open_step_only_when_nobody_else_still_can() {
        let mut r = Req::new(def(json!({"steps": [
            {"id": "a", "label": "A"},
            {"id": "b", "label": "B"}
        ]})));
        r.pool = vec!["ann".into(), "rita".into()];
        assert_eq!(r.turn("rita").unwrap().refusal, Some(Refusal::Requested));
        // Ann approved A, so she can't approve B: Rita is all that's left.
        r.approvals.push(approval("a", "ann", 1));
        assert!(r.turn("rita").unwrap().can_act);
    }

    #[test]
    fn a_named_step_never_falls_back_to_the_requester() {
        let mut r = Req::new(def(json!({"steps": [
            {"id": "it", "label": "IT", "approvers": ["rita"]}
        ]})));
        r.pool = vec!["rita".into()];
        assert_eq!(r.turn("rita").unwrap().refusal, Some(Refusal::Requested));
    }

    #[test]
    fn open_steps_are_for_admins_and_payment_releasers_only() {
        let r = Req::new(def(json!({"steps": [{"id": "fin", "label": "Finance"}]})));
        assert_eq!(r.turn("ivan").unwrap().refusal, Some(Refusal::NotOpen));
    }

    #[test]
    fn a_named_reviewer_needs_no_company_role() {
        // IT's ivan isn't in the open pool, but is named on the step.
        let r = Req::new(def(json!({"steps": [
            {"id": "it", "label": "IT review", "approvers": ["ivan"]}
        ]})));
        assert!(r.turn("ivan").unwrap().can_act);
        assert_eq!(r.turn("ann").unwrap().refusal, Some(Refusal::NotAnApprover));
    }

    #[test]
    fn one_person_gives_a_request_one_approval() {
        let mut r = Req::new(def(json!({"steps": [
            {"id": "a", "label": "A"},
            {"id": "b", "label": "B"}
        ]})));
        r.approvals.push(approval("a", "ann", 1));
        let t = r.turn("ann").unwrap();
        assert_eq!(t.step_id, "b");
        assert_eq!(
            t.refusal,
            Some(Refusal::AlreadyApprovedRequest {
                step_id: "a".into()
            })
        );
        assert_eq!(t.others, ["fran"]);
    }

    #[test]
    fn approving_an_open_step_doesnt_use_up_a_later_named_reviewer() {
        let mut r = Req::new(def(json!({"steps": [
            {"id": "fin", "label": "Finance"},
            {"id": "cfo", "label": "CFO", "approvers": ["ann"], "min_amount_cents": 1_000_000}
        ]})));
        r.core.expected_amount_cents = Some(5_000_000);
        assert!(matches!(
            r.turn("ann").unwrap().refusal,
            Some(Refusal::LastApprover { .. })
        ));
        assert!(r.turn("fran").unwrap().can_act);
        r.core.expected_amount_cents = Some(100);
        assert!(r.turn("ann").unwrap().can_act);
    }

    #[test]
    fn agents_never_review() {
        let r = Req::new(def(json!({"steps": [{"id": "fin", "label": "Finance"}]})));
        let t = turn(
            &Context {
                def: &r.def,
                core: &r.core,
                answers: &r.answers,
                approvals: &[],
                requesters: &r.requesters,
                open_pool: &r.pool,
            },
            "claude",
            false,
        )
        .unwrap();
        assert_eq!(t.refusal, Some(Refusal::NotAPerson));
    }

    #[test]
    fn require_w9_needs_a_tax_form_field_and_is_checked_at_submission() {
        let d = |field: Value| {
            serde_json::from_value::<RequestWorkflowDef>(json!({
                "sections": [{"id": "docs", "title": "Docs", "fields": [field]}],
                "steps": [{"id": "fin", "label": "Finance"}],
                "complete": {"require_w9": true}
            }))
            .unwrap()
        };
        let contract =
            d(json!({"id": "c", "label": "Contract", "type": "file", "doc_kind": "contract"}));
        assert_eq!(
            contract.validate(Outcome::NewVendor),
            Err(DefError::W9NeedsAField)
        );
        // An optional W-9 field: submission still asks for it.
        let w9 = d(json!({"id": "w9", "label": "W-9", "type": "file", "doc_kind": "w9"}));
        assert_eq!(w9.validate(Outcome::NewVendor), Ok(()));
        let ready = core(
            json!({"vendor_name": "A", "email": "a@a.com", "purpose": "x", "spend_kind": "one_time"}),
        );
        let problems = check_submission(&w9, Outcome::NewVendor, &ready, &Answers::new(), &[]);
        assert_eq!(
            problems
                .iter()
                .map(|p| p.field.as_str())
                .collect::<Vec<_>>(),
            ["w9"]
        );
        let filed = [Attached {
            field_id: Some("w9".into()),
            kind: DocKind::W8,
        }];
        assert!(
            check_submission(&w9, Outcome::NewVendor, &ready, &Answers::new(), &filed).is_empty()
        );
    }

    #[test]
    fn a_tax_form_field_takes_only_tax_forms() {
        assert!(DocKind::W8.fits(DocKind::W9));
        assert!(!DocKind::Other.fits(DocKind::W9));
        assert!(DocKind::Other.fits(DocKind::Contract));
        assert!(!DocKind::Contract.fits(DocKind::Coi));
    }

    #[test]
    fn a_new_vendor_needs_a_tax_form_when_the_workflow_says_so() {
        let t = new_vendor_template();
        assert!(completion_problem(&t, Outcome::NewVendor, &[]).is_some());
        let w8 = [Attached {
            field_id: None,
            kind: DocKind::W8,
        }];
        assert_eq!(completion_problem(&t, Outcome::NewVendor, &w8), None);
    }

    #[test]
    fn duplicates_match_by_name_domain_or_account() {
        let c = core(json!({"vendor_name": "Acme, Inc.", "email": "ap@acme.com",
                            "account_number": "AC-1001"}));
        let accts = vec!["ac 1001".to_owned()];
        let none: Vec<String> = vec![];
        assert_eq!(
            duplicate_reasons(
                &c,
                &KnownVendor {
                    name: "ACME",
                    email: Some("billing@acme.com"),
                    account_numbers: &accts
                }
            ),
            ["name", "email_domain", "account_number"]
        );
        assert!(
            duplicate_reasons(
                &c,
                &KnownVendor {
                    name: "Other",
                    email: Some("x@gmail.com"),
                    account_numbers: &none
                }
            )
            .is_empty()
        );
        // A shared mailbox domain is not a match.
        let g = core(json!({"vendor_name": "Zed", "email": "zed@gmail.com"}));
        assert!(
            duplicate_reasons(
                &g,
                &KnownVendor {
                    name: "Other",
                    email: Some("x@gmail.com"),
                    account_numbers: &none
                }
            )
            .is_empty()
        );
    }

    #[test]
    fn lifecycle_round_trips() {
        for l in [
            Lifecycle::Draft,
            Lifecycle::Submitted,
            Lifecycle::SentBack,
            Lifecycle::Completed,
            Lifecycle::Declined,
            Lifecycle::Withdrawn,
        ] {
            assert_eq!(Lifecycle::parse(l.as_str()), Some(l));
            assert_eq!(serde_json::to_value(l).unwrap(), json!(l.as_str()));
        }
        for k in [DocKind::W9, DocKind::OrderForm, DocKind::Coi] {
            assert_eq!(DocKind::parse(k.as_str()), Some(k));
        }
    }
}
