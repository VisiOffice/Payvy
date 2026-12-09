//! Creating Airwallex beneficiaries from details a person typed (#212).
//!
//! The fields a beneficiary needs differ by bank country, currency, rail
//! and whether the payee is a company or a person, so they come from
//! Airwallex's form schema, never from a form written here. A person's
//! values are keyed by the schema's `path` and passed straight through:
//! [`NewBeneficiary`] holds them only for the call, its `Debug` shows
//! paths and never values, and what comes back is a [`Beneficiary`]
//! (last four and fingerprint). Every error text goes through
//! `redact_numbers`.
//!
//! Creating is never retried: Airwallex documents no idempotency key for
//! it. (The one re-send is the shared re-login after a 401, which
//! Airwallex answers before it reads the request.)

use std::collections::BTreeMap;
use std::fmt;

use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{Airwallex, AirwallexRail, Beneficiary, last_four};
use crate::{BankError, redact_numbers};

/// Whether the payee is a business or an individual.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityType {
    Company,
    Personal,
}

impl EntityType {
    pub fn as_str(self) -> &'static str {
        match self {
            EntityType::Company => "COMPANY",
            EntityType::Personal => "PERSONAL",
        }
    }

    /// `company` or `personal` (any case).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "company" => Some(EntityType::Company),
            "personal" => Some(EntityType::Personal),
            _ => None,
        }
    }
}

/// Paths Payvy sets itself from the scenario. A person's values never
/// replace them.
pub const FIXED_PATHS: [&str; 8] = [
    "beneficiary.entity_type",
    "beneficiary.type",
    "beneficiary.bank_details.bank_country_code",
    "beneficiary.bank_details.account_currency",
    "beneficiary.bank_details.local_clearing_system",
    "beneficiary.address.country_code",
    "transfer_method",
    "transfer_methods",
];

/// Which form: one per bank country, currency, rail and entity type (and
/// the address country, which decides the address fields).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeneficiarySchemaQuery {
    pub bank_country: String,
    pub currency: String,
    pub rail: AirwallexRail,
    pub entity_type: EntityType,
    pub address_country: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FormOption {
    pub value: String,
    pub label: String,
}

/// One field of the form, as Airwallex describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FormField {
    /// Where the value goes in the request, e.g.
    /// `beneficiary.bank_details.account_number`. Values are keyed by it.
    pub path: String,
    pub key: String,
    pub label: String,
    pub description: Option<String>,
    /// Airwallex's sample value, for a placeholder.
    pub example: Option<String>,
    pub required: bool,
    /// A disabled field is not shown: its default is sent.
    pub enabled: bool,
    pub default: Option<String>,
    /// Airwallex's regular expression for the value (JavaScript syntax;
    /// some use look-ahead).
    pub pattern: Option<String>,
    /// `INPUT`, `SELECT`, `RADIO`, `DYNAMIC_SELECT`, `TRANSFER_METHOD`.
    pub kind: String,
    pub options: Vec<FormOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BeneficiaryForm {
    pub fields: Vec<FormField>,
}

/// A field Airwallex refused, by path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldError {
    pub path: String,
    pub code: String,
    pub message: Option<String>,
    /// e.g. `{"length_min": 5, "length_max": 200}`.
    pub params: Value,
}

/// Why validating or creating a beneficiary didn't succeed.
#[derive(Debug, PartialEq, Eq)]
pub enum BeneficiaryError {
    /// Airwallex checked the details and listed every field it refused.
    /// Nothing was created.
    Fields(Vec<FieldError>),
    Bank(BankError),
}

impl From<BankError> for BeneficiaryError {
    fn from(e: BankError) -> Self {
        BeneficiaryError::Bank(e)
    }
}

/// Typed bank details for one beneficiary. Holds full numbers for the
/// length of one call: never `Debug`-printed with its values, never
/// logged, never stored.
pub struct NewBeneficiary {
    pub schema: BeneficiarySchemaQuery,
    /// Schema path → value, for every field other than [`FIXED_PATHS`].
    pub values: BTreeMap<String, String>,
}

impl fmt::Debug for NewBeneficiary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewBeneficiary")
            .field("schema", &self.schema)
            .field("paths", &self.values.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

fn path_ok(path: &str) -> bool {
    let parts: Vec<&str> = path.split('.').collect();
    parts.len() <= 4
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

fn put(root: &mut Map<String, Value>, path: &str, value: Value) -> Result<(), BankError> {
    if !path_ok(path) {
        return Err(BankError::Refused(format!("{path} is not a field path")));
    }
    let mut parts: Vec<&str> = path.split('.').collect();
    let last = parts.pop().unwrap_or_default();
    let mut node = root;
    for part in parts {
        let next = node
            .entry(part.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        node = next
            .as_object_mut()
            .ok_or_else(|| BankError::Refused(format!("{path} is inside a value")))?;
    }
    node.insert(last.to_owned(), value);
    Ok(())
}

impl NewBeneficiary {
    /// The request body for validate and create: the person's values at
    /// their paths, then the scenario's own fields over them.
    fn body(&self) -> Result<Value, BankError> {
        let mut root = Map::new();
        for (path, value) in &self.values {
            if FIXED_PATHS.contains(&path.as_str()) {
                continue;
            }
            put(&mut root, path, json!(value))?;
        }
        let s = &self.schema;
        let fixed = [
            ("beneficiary.entity_type", json!(s.entity_type.as_str())),
            ("beneficiary.type", json!("BANK_ACCOUNT")),
            (
                "beneficiary.bank_details.bank_country_code",
                json!(s.bank_country),
            ),
            (
                "beneficiary.bank_details.account_currency",
                json!(s.currency),
            ),
            (
                "beneficiary.bank_details.local_clearing_system",
                json!(s.rail.local_clearing_system()),
            ),
            ("beneficiary.address.country_code", json!(s.address_country)),
            ("transfer_methods", json!(["LOCAL"])),
        ];
        for (path, value) in fixed {
            put(&mut root, path, value)?;
        }
        Ok(Value::Object(root))
    }

    /// The account number or IBAN typed, trimmed; empty for a check.
    fn number(&self) -> &str {
        self.values
            .get("beneficiary.bank_details.iban")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.values.get("beneficiary.bank_details.account_number"))
            .map(|s| s.trim())
            .unwrap_or("")
    }

    /// The last four letters or digits of the account, if there is one.
    pub fn last_four(&self) -> Option<String> {
        let number = self.number();
        (!number.is_empty()).then(|| last_four(number))
    }

    /// The destination fingerprint the beneficiary these details create
    /// will have ([`super::beneficiary_fingerprint`], the same fields and
    /// order as [`Beneficiary::fingerprint`]): so details held before the
    /// beneficiary exists can be checked against it once it does.
    pub fn fingerprint(&self) -> String {
        let value = |path: &str| self.values.get(path).map(String::as_str).unwrap_or("");
        super::beneficiary_fingerprint(
            &self.schema.bank_country,
            &self.schema.currency,
            self.schema.rail.local_clearing_system(),
            value("beneficiary.bank_details.account_routing_type1"),
            value("beneficiary.bank_details.account_routing_value1"),
            value("beneficiary.bank_details.account_routing_type2"),
            value("beneficiary.bank_details.account_routing_value2"),
            self.number(),
        )
    }

    /// What the beneficiary will show as, e.g. `USD ACH ••4321`: the same
    /// shape as [`Beneficiary::display`], last four only.
    pub fn display(&self) -> String {
        let label = self.schema.rail.local_clearing_system();
        let currency = self.schema.currency.trim().to_ascii_uppercase();
        let number = self
            .values
            .get("beneficiary.bank_details.iban")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.values.get("beneficiary.bank_details.account_number"))
            .map(|s| s.trim())
            .unwrap_or("");
        if number.is_empty() {
            format!("{currency} {label}")
        } else {
            format!("{currency} {label} ••{}", last_four(number))
        }
    }
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn humanize(key: &str) -> String {
    let words = key.replace('_', " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// One field from either schema shape: the form schema nests its UI under
/// `field`; the API schema has only `key`, `path`, `required` and `rule`.
fn form_field(item: &Value) -> Option<FormField> {
    let ui = &item["field"];
    let path = item["path"].as_str().filter(|s| !s.is_empty())?.to_owned();
    let key = ui["key"]
        .as_str()
        .or_else(|| item["key"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| path.rsplit('.').next().unwrap_or_default().to_owned());
    let label = ui["label"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| humanize(&key));
    let options = ui["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            let value = text(&o["value"])?;
            let label = o["label"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| value.clone());
            Some(FormOption { value, label })
        })
        .collect();
    Some(FormField {
        path,
        key,
        label,
        description: ui["description"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        example: text(&ui["example"]),
        required: item["required"].as_bool().unwrap_or(false),
        enabled: item["enabled"].as_bool().unwrap_or(true),
        default: text(&ui["default"]),
        pattern: item["rule"]["pattern"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        kind: ui["type"].as_str().unwrap_or("INPUT").to_owned(),
        options,
    })
}

/// Every field error in a `validation_failed` answer, scrubbed.
fn field_errors(body: &Value) -> Vec<FieldError> {
    body["details"]["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let params = match &e["params"] {
                Value::Object(m) => Value::Object(
                    m.iter()
                        .map(|(k, v)| {
                            let v = match v {
                                Value::String(s) => Value::String(redact_numbers(s)),
                                other => other.clone(),
                            };
                            (k.clone(), v)
                        })
                        .collect(),
                ),
                _ => Value::Null,
            };
            FieldError {
                path: redact_numbers(e["source"].as_str().unwrap_or("")),
                code: redact_numbers(e["code"].as_str().unwrap_or("")),
                message: e["message"].as_str().map(redact_numbers),
                params,
            }
        })
        .collect()
}

impl Airwallex {
    /// The fields Airwallex asks for in this scenario (its form schema:
    /// paths, required, validation patterns, labels and options). Needs
    /// Beneficiaries Write on the key. Creates nothing.
    pub async fn beneficiary_schema(
        &self,
        q: &BeneficiarySchemaQuery,
    ) -> Result<BeneficiaryForm, BankError> {
        let body = json!({
            "bank_country_code": q.bank_country,
            "account_currency": q.currency,
            "transfer_method": "LOCAL",
            "local_clearing_system": q.rail.local_clearing_system(),
            "entity_type": q.entity_type.as_str(),
            "country_code": q.address_country,
        });
        let resp = self
            .post_ok(self.url("/beneficiary_form_schemas/generate", &[])?, body)
            .await?;
        let items = resp["fields"].as_array().ok_or_else(|| {
            BankError::Unclear("Airwallex returned an unknown beneficiary schema shape".into())
        })?;
        Ok(BeneficiaryForm {
            fields: items.iter().filter_map(form_field).collect(),
        })
    }

    async fn post_beneficiary(
        &self,
        path: &str,
        b: &NewBeneficiary,
    ) -> Result<Value, BeneficiaryError> {
        let body = b.body()?;
        let (status, resp) = self
            .request(reqwest::Method::POST, self.url(path, &[])?, Some(body))
            .await?;
        if (200..300).contains(&status) {
            return Ok(resp);
        }
        if (400..500).contains(&status) && !matches!(status, 401 | 403 | 429) {
            let fields = field_errors(&resp);
            if !fields.is_empty() {
                return Err(BeneficiaryError::Fields(fields));
            }
        }
        Err(BeneficiaryError::Bank(self.error_from(status, &resp)))
    }

    /// Checks the details and lists every field error at once. Creates
    /// nothing.
    pub async fn validate_beneficiary(&self, b: &NewBeneficiary) -> Result<(), BeneficiaryError> {
        self.post_beneficiary("/beneficiaries/validate", b)
            .await
            .map(|_| ())
    }

    /// Creates the beneficiary. Called once per person's confirmation and
    /// never retried: an unclear answer may have created it.
    pub async fn create_beneficiary(
        &self,
        b: &NewBeneficiary,
    ) -> Result<Beneficiary, BeneficiaryError> {
        let resp = self.post_beneficiary("/beneficiaries/create", b).await?;
        Ok(Self::parse_beneficiary(&resp)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ach(values: &[(&str, &str)]) -> NewBeneficiary {
        NewBeneficiary {
            schema: BeneficiarySchemaQuery {
                bank_country: "US".into(),
                currency: "USD".into(),
                rail: AirwallexRail::Ach,
                entity_type: EntityType::Company,
                address_country: "US".into(),
            },
            values: values
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn the_body_puts_values_at_their_paths_and_the_scenario_over_them() {
        let b = ach(&[
            ("beneficiary.bank_details.account_number", "000987654321"),
            (
                "beneficiary.bank_details.account_routing_value1",
                "021000021",
            ),
            ("beneficiary.bank_details.account_routing_type1", "aba"),
            ("beneficiary.address.city", "Mesa"),
            // A person can't change the scenario.
            ("beneficiary.bank_details.local_clearing_system", "FEDWIRE"),
            ("nickname", "Acme"),
        ]);
        let body = b.body().unwrap();
        let d = &body["beneficiary"]["bank_details"];
        assert_eq!(d["account_number"], "000987654321");
        assert_eq!(d["local_clearing_system"], "ACH");
        assert_eq!(d["bank_country_code"], "US");
        assert_eq!(d["account_currency"], "USD");
        assert_eq!(body["beneficiary"]["entity_type"], "COMPANY");
        assert_eq!(body["beneficiary"]["type"], "BANK_ACCOUNT");
        assert_eq!(body["beneficiary"]["address"]["country_code"], "US");
        assert_eq!(body["beneficiary"]["address"]["city"], "Mesa");
        assert_eq!(body["transfer_methods"], json!(["LOCAL"]));
        assert_eq!(body["nickname"], "Acme");
        assert_eq!(b.display(), "USD ACH ••4321");

        assert!(ach(&[("beneficiary.Bank", "x")]).body().is_err());
        assert!(ach(&[("a.b.c.d.e", "x")]).body().is_err());
        assert!(
            ach(&[("nickname", "x"), ("nickname.inner", "y")])
                .body()
                .is_err()
        );
    }

    #[test]
    fn debug_never_shows_a_value() {
        let b = ach(&[("beneficiary.bank_details.account_number", "000987654321")]);
        let shown = format!("{b:?}");
        assert!(shown.contains("account_number"), "{shown}");
        assert!(!shown.contains("000987654321"), "{shown}");
    }

    #[test]
    fn both_schema_shapes_read_as_fields() {
        let form = form_field(&json!({
            "enabled": false, "path": "beneficiary.bank_details.account_routing_type1",
            "required": true, "rule": { "pattern": "^aba$", "type": "string" },
            "field": { "key": "account_routing_type1", "default": "aba", "label": "Routing code type",
                       "type": "INPUT", "example": "aba" }
        }))
        .unwrap();
        assert!(!form.enabled);
        assert_eq!(form.default.as_deref(), Some("aba"));
        assert_eq!(form.label, "Routing code type");
        let api = form_field(&json!({
            "key": "account_number", "path": "beneficiary.bank_details.account_number",
            "required": true, "rule": { "pattern": "^[0-9]{1,17}$", "type": "string" }
        }))
        .unwrap();
        assert!(api.enabled);
        assert_eq!(api.label, "Account number");
        assert_eq!(api.pattern.as_deref(), Some("^[0-9]{1,17}$"));
        assert!(form_field(&json!({ "key": "x" })).is_none());
    }

    #[test]
    fn field_errors_are_all_kept_and_scrubbed() {
        let errors = field_errors(
            &json!({ "code": "validation_failed", "details": { "errors": [
            { "source": "beneficiary.address.postcode", "code": "030" },
            { "source": "beneficiary.bank_details.account_number", "code": "018",
              "message": "000987654321 is too long", "params": { "length_max": 17, "seen": "000987654321" } }
        ] } }),
        );
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].path, "beneficiary.address.postcode");
        assert_eq!(errors[1].params["length_max"], 17);
        let shown = serde_json::to_string(&errors).unwrap();
        assert!(!shown.contains("000987654321"), "{shown}");
    }
}
