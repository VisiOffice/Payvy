//! Airwallex Issuing API: delegate cardholders, virtual commercial cards,
//! `ALL_TIME` spending limits, and `card_transactions`.
//!
//! Payvy never fetches sensitive PAN, security code, or token data from
//! Airwallex. Only the card id and last four digits leave this module.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Number, Value, json};

use super::{Airwallex, exact_minor, format_major, path_id};
use crate::cards::{CardLimit, CardRoom, LimitInterval, ManagedCard};
use crate::{BankError, Card, CardTransaction};

const ISSUING_CURRENCY: &str = "USD";

/// A cardholder returned by Airwallex Issuing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AirwallexCardholder {
    pub cardholder_id: String,
    pub email: Option<String>,
    /// `READY`, `PENDING`, `INCOMPLETE`, `DISABLED`, …
    pub status: String,
    /// `DELEGATE` or `INDIVIDUAL`.
    pub kind: String,
}

impl AirwallexCardholder {
    pub fn is_ready_delegate(&self) -> bool {
        self.kind == "DELEGATE" && self.status == "READY"
    }

    fn from_value(v: &Value) -> Option<Self> {
        let cardholder_id = v["cardholder_id"]
            .as_str()
            .filter(|s| !s.is_empty())?
            .to_owned();
        let email = v["email"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let status = v["status"]
            .as_str()
            .unwrap_or("UNKNOWN")
            .trim()
            .to_ascii_uppercase();
        let kind = v["type"]
            .as_str()
            .unwrap_or("UNKNOWN")
            .trim()
            .to_ascii_uppercase();
        Some(Self {
            cardholder_id,
            email,
            status,
            kind,
        })
    }
}

fn parse_interval(s: &str) -> Option<LimitInterval> {
    match s.trim().to_ascii_uppercase().as_str() {
        "PER_TRANSACTION" => Some(LimitInterval::PerTransaction),
        "DAILY" => Some(LimitInterval::Daily),
        "WEEKLY" => Some(LimitInterval::Weekly),
        "MONTHLY" => Some(LimitInterval::Monthly),
        "QUARTERLY" => Some(LimitInterval::Quarterly),
        "YEARLY" => Some(LimitInterval::Yearly),
        "ALL_TIME" => Some(LimitInterval::AllTime),
        _ => None,
    }
}

/// Extracts only the final four digits from a non-PCI card summary object.
/// Accepts explicit `last4` / `last_four` fields or a masked string containing
/// at least four `*` characters ending in four ASCII digits. Never accepts an
/// unmasked PAN.
fn extract_masked_last_four(obj: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["last4", "last_four", "lastFour"] {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            let digits: String = s.chars().filter(char::is_ascii_digit).collect();
            if digits.len() == 4 {
                return Some(digits);
            }
        }
    }
    for v in obj.values() {
        let Some(s) = v.as_str() else { continue };
        let trimmed = s.trim();
        if trimmed.len() < 8 || trimmed.len() > 24 {
            continue;
        }
        let stars = trimmed.bytes().filter(|&b| b == b'*').count();
        if stars < 4 {
            continue;
        }
        let tail: String = trimmed
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if tail.len() == 4 && tail.bytes().all(|b| b.is_ascii_digit()) {
            return Some(tail);
        }
    }
    None
}

fn map_card_status(raw: &str) -> &'static str {
    match raw.trim().to_ascii_uppercase().as_str() {
        "ACTIVE" => "active",
        "INACTIVE" => "frozen",
        "PENDING" => "pending",
        "CLOSED" | "BLOCKED" | "LOST" | "STOLEN" | "FAILED" => "cancelled",
        _ => "unknown",
    }
}

fn parse_card(v: &Value) -> Option<Card> {
    let obj = v.as_object()?;
    let id = obj
        .get("card_id")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let last_four = extract_masked_last_four(obj).unwrap_or_default();
    let nickname = obj
        .get("nick_name")
        .or_else(|| obj.get("nickname"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let name_on_card = obj
        .get("name_on_card")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let status = obj
        .get("card_status")
        .or_else(|| obj.get("status"))
        .and_then(Value::as_str)
        .map(map_card_status)
        .unwrap_or("unknown")
        .to_owned();
    let card_type = obj.get("form_factor").and_then(Value::as_str).map(|s| {
        match s.trim().to_ascii_uppercase().as_str() {
            "VIRTUAL" => "virtual".to_owned(),
            "PHYSICAL" => "physical".to_owned(),
            other => other.to_ascii_lowercase(),
        }
    });
    let kind = match obj
        .get("program")
        .and_then(|p| p.get("type"))
        .and_then(Value::as_str)
        .map(str::to_ascii_uppercase)
        .as_deref()
    {
        Some("CREDIT" | "DEFERRED_DEBIT") => "credit",
        _ => "debit",
    }
    .to_owned();
    Some(Card {
        id,
        last_four,
        nickname,
        name_on_card,
        kind,
        status,
        card_type,
    })
}

fn parse_limits(body: &Value) -> Result<CardRoom, BankError> {
    let currency = body["currency"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            BankError::Unclear("Airwallex returned card limits without a currency".into())
        })?;
    if !currency.eq_ignore_ascii_case(ISSUING_CURRENCY) {
        return Err(BankError::Refused(format!(
            "Airwallex card limit currency {currency} is not supported; only USD cards are supported"
        )));
    }
    let items = body["limits"].as_array().ok_or_else(|| {
        BankError::Unclear("Airwallex returned an unknown card limits shape".into())
    })?;
    // Prefer the ALL_TIME entry; otherwise take the first entry so a card
    // with another interval can be previewed before switching to per-bill.
    let chosen = items
        .iter()
        .find(|l| {
            l["interval"]
                .as_str()
                .is_some_and(|i| i.eq_ignore_ascii_case("ALL_TIME"))
        })
        .or_else(|| items.first())
        .ok_or_else(|| BankError::Unclear("Airwallex returned no limits on this card".into()))?;
    let interval = chosen["interval"]
        .as_str()
        .and_then(parse_interval)
        .ok_or_else(|| {
            BankError::Unclear("Airwallex returned an unrecognised card limit interval".into())
        })?;
    let amount_cents = exact_minor(&chosen["amount"], ISSUING_CURRENCY)
        .filter(|&c| c >= 0)
        .ok_or_else(|| {
            BankError::Unclear("Airwallex returned a card limit amount that is not exact".into())
        })?;
    let remaining_cents = if chosen["remaining"].is_null() {
        None
    } else {
        Some(
            exact_minor(&chosen["remaining"], ISSUING_CURRENCY)
                .filter(|&c| c >= 0)
                .ok_or_else(|| {
                    BankError::Unclear(
                        "Airwallex returned a remaining card limit that is not exact".into(),
                    )
                })?,
        )
    };
    Ok(CardRoom {
        limit: CardLimit {
            amount_cents,
            interval,
        },
        remaining_cents,
    })
}

fn decimal_json_number(amount_cents: i64) -> Result<Number, BankError> {
    let text = format_major(amount_cents, ISSUING_CURRENCY);
    serde_json::from_str::<Number>(&text)
        .map_err(|_| BankError::Refused("card limit amount is not a valid decimal number".into()))
}

fn status_rank(status: &str) -> u8 {
    match status {
        "CLEARED" => 3,
        "REVERSED" | "EXPIRED" => 2,
        "AUTHORIZED" => 1,
        _ => 0,
    }
}

fn billing_amount_for(item: &Value, status: &str, currency: &str) -> Option<i64> {
    let ba = &item["billing_amounts"];
    let pick = |key: &str| {
        if ba.is_object() && !ba[key].is_null() {
            exact_minor(&ba[key], currency).map(i64::abs)
        } else {
            None
        }
    };
    let positive = |v: Option<i64>| v.filter(|&c| c > 0);
    let from_amounts = match status {
        "CLEARED" => positive(pick("total_cleared")).or_else(|| positive(pick("total_authorized"))),
        "AUTHORIZED" => {
            positive(pick("total_pending")).or_else(|| positive(pick("total_authorized")))
        }
        "REVERSED" => {
            positive(pick("total_reversed")).or_else(|| positive(pick("total_authorized")))
        }
        "EXPIRED" => positive(pick("total_expired")).or_else(|| positive(pick("total_authorized"))),
        _ => positive(pick("total_authorized")),
    };
    from_amounts.or_else(|| {
        if !item["billing_amount"].is_null() {
            exact_minor(&item["billing_amount"], currency)
                .map(i64::abs)
                .filter(|&c| c > 0)
        } else {
            None
        }
    })
}

fn parse_card_transaction_row(
    item: &Value,
    default_card_id: &str,
) -> Option<(String, bool, CardTransaction, String)> {
    let status = item["status"].as_str()?.trim().to_ascii_uppercase();
    if matches!(status.as_str(), "DECLINED" | "VERIFIED") {
        return None;
    }
    let direction = item["fund_direction"]
        .as_str()
        .unwrap_or("DEBIT")
        .trim()
        .to_ascii_uppercase();
    if direction == "NO_MOVEMENT" {
        return None;
    }
    let is_credit = match direction.as_str() {
        "CREDIT" => true,
        "DEBIT" => false,
        _ => return None,
    };
    let currency = item["billing_currency"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(ISSUING_CURRENCY);
    if !currency.eq_ignore_ascii_case(ISSUING_CURRENCY) {
        return None;
    }
    let abs_cents = billing_amount_for(item, &status, currency)?;
    let amount_cents = if is_credit { abs_cents } else { -abs_cents };
    let id = item["id"].as_str().filter(|s| !s.is_empty())?.to_owned();
    let lifecycle_id = item["lifecycle_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&id)
        .to_owned();
    let card_id = item["card_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(default_card_id)
        .to_owned();
    let created_at = item["created_at"]
        .as_str()
        .filter(|s| !s.is_empty())?
        .to_owned();
    let updated_at = item["updated_at"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&created_at)
        .to_owned();
    let posted_at = if status == "CLEARED" {
        Some(updated_at.clone())
    } else {
        None
    };
    let counterparty = item["merchant"]["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    // Debits collapse by lifecycle_id into one charge; credits (refunds) keep
    // their own key so a refund sharing a lifecycle_id never overwrites its debit.
    let key = if is_credit {
        format!("refund:{id}")
    } else {
        lifecycle_id
    };
    let txn = CardTransaction {
        id: key.clone(),
        card_id,
        amount_cents,
        status,
        counterparty,
        created_at,
        posted_at,
        link: None,
    };
    Some((key, is_credit, txn, updated_at))
}

impl Airwallex {
    /// Lists cardholders on the Airwallex account (`GET /api/v1/issuing/cardholders`).
    pub async fn list_cardholders(&self) -> Result<Vec<AirwallexCardholder>, BankError> {
        let mut out = Vec::new();
        for page_num in 0..50usize {
            let params = vec![
                ("page_num", page_num.to_string()),
                ("page_size", "100".into()),
            ];
            let body = self
                .get_ok(self.url("/issuing/cardholders", &params)?)
                .await?;
            let items = body["items"].as_array().ok_or_else(|| {
                BankError::Unclear("Airwallex returned an unknown cardholders shape".into())
            })?;
            for item in items {
                if let Some(h) = AirwallexCardholder::from_value(item) {
                    out.push(h);
                }
            }
            if !body["has_more"].as_bool().unwrap_or(false) {
                return Ok(out);
            }
        }
        Ok(out)
    }

    /// Reads one cardholder (`GET /api/v1/issuing/cardholders/{id}`).
    pub async fn get_cardholder(&self, id: &str) -> Result<AirwallexCardholder, BankError> {
        let body = self
            .get_ok(self.url(&format!("/issuing/cardholders/{}", path_id(id)?), &[])?)
            .await?;
        AirwallexCardholder::from_value(&body)
            .ok_or_else(|| BankError::Unclear("Airwallex returned an incomplete cardholder".into()))
    }

    /// Creates a non-personalized `DELEGATE` cardholder (`POST /api/v1/issuing/cardholders/create`).
    pub async fn create_delegate_cardholder(
        &self,
        email: &str,
    ) -> Result<AirwallexCardholder, BankError> {
        let email = email.trim();
        if email.is_empty() || !email.contains('@') {
            return Err(BankError::Refused(
                "enter a valid email address for the delegate cardholder".into(),
            ));
        }
        let body = self
            .post_ok(
                self.url("/issuing/cardholders/create", &[])?,
                json!({
                    "type": "DELEGATE",
                    "email": email,
                }),
            )
            .await?;
        AirwallexCardholder::from_value(&body).ok_or_else(|| {
            BankError::Unclear("Airwallex did not return the created cardholder".into())
        })
    }

    /// Lists cards (`GET /api/v1/issuing/cards`). Non-PCI summary only.
    pub async fn list_cards(&self) -> Result<Vec<Card>, BankError> {
        let mut out = Vec::new();
        for page_num in 0..50usize {
            let params = vec![
                ("page_num", page_num.to_string()),
                ("page_size", "100".into()),
            ];
            let body = self.get_ok(self.url("/issuing/cards", &params)?).await?;
            let items = body["items"].as_array().ok_or_else(|| {
                BankError::Unclear("Airwallex returned an unknown cards shape".into())
            })?;
            for item in items {
                if let Some(c) = parse_card(item) {
                    out.push(c);
                }
            }
            if !body["has_more"].as_bool().unwrap_or(false) {
                return Ok(out);
            }
        }
        Ok(out)
    }

    /// Probes whether the key can read Issuing cards (single page of 1).
    pub async fn probe_cards(&self) -> Result<(), BankError> {
        let params = vec![("page_num", "0".into()), ("page_size", "1".into())];
        self.get_ok(self.url("/issuing/cards", &params)?).await?;
        Ok(())
    }

    /// Reads the remaining limits of a card (`GET /api/v1/issuing/cards/{id}/limits`).
    pub async fn card_limits(&self, card_id: &str) -> Result<CardRoom, BankError> {
        let body = self
            .get_ok(self.url(&format!("/issuing/cards/{}/limits", path_id(card_id)?), &[])?)
            .await?;
        parse_limits(&body)
    }

    async fn get_card_raw(&self, card_id: &str) -> Result<Value, BankError> {
        self.get_ok(self.url(&format!("/issuing/cards/{}", path_id(card_id)?), &[])?)
            .await
    }

    /// Reads a card (`GET /api/v1/issuing/cards/{id}`) and its remaining limits
    /// (`GET /api/v1/issuing/cards/{id}/limits`). Verifies it is a reusable
    /// virtual card.
    pub async fn get_card(&self, card_id: &str) -> Result<ManagedCard, BankError> {
        let body = self.get_card_raw(card_id).await?;
        let unclear =
            || BankError::Unclear("Airwallex did not confirm a manageable virtual card".into());
        let card = parse_card(&body).ok_or_else(unclear)?;
        if card.id != card_id {
            return Err(BankError::Unclear(
                "Airwallex returned a different card".into(),
            ));
        }
        if card.card_type.as_deref() != Some("virtual") || card.last_four.len() != 4 {
            return Err(unclear());
        }
        let allowed_count = body["authorization_controls"]["allowed_transaction_count"]
            .as_str()
            .map(str::to_ascii_uppercase);
        if allowed_count.as_deref() == Some("SINGLE") {
            return Err(BankError::Refused(
                "Single-use Airwallex cards cannot use per-bill funding; choose a multi-use virtual card".into(),
            ));
        }
        if allowed_count.as_deref() != Some("MULTIPLE") {
            return Err(unclear());
        }
        let holder_id = body["cardholder_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(unclear)?
            .to_owned();
        let room = self.card_limits(card_id).await?;
        Ok(ManagedCard {
            card,
            limit: room.limit,
            remaining_cents: room.remaining_cents,
            holder_id,
            account_id: None,
            kind: None,
        })
    }

    /// Finds an existing card previously created for `request_id` (matched via
    /// `metadata.payvy_issue_attempt_id` or `request_id`). Used to adopt an
    /// already-created card on duplicate `request_id` without creating a second.
    pub async fn find_card_by_request_id(
        &self,
        request_id: &str,
        cardholder_id: &str,
    ) -> Result<Option<ManagedCard>, BankError> {
        let mut out = Vec::new();
        for page_num in 0..50usize {
            let params = vec![
                ("cardholder_id", cardholder_id.to_owned()),
                ("page_num", page_num.to_string()),
                ("page_size", "100".into()),
            ];
            let body = self.get_ok(self.url("/issuing/cards", &params)?).await?;
            let items = body["items"].as_array().ok_or_else(|| {
                BankError::Unclear("Airwallex returned an unknown cards shape".into())
            })?;
            for item in items {
                if let Some(id) = item["card_id"]
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .filter(|s| !s.is_empty())
                {
                    out.push(id.to_owned());
                }
            }
            if !body["has_more"].as_bool().unwrap_or(false) {
                break;
            }
        }
        for id in out {
            let raw = self.get_card_raw(&id).await?;
            let matches_meta = raw["metadata"]["payvy_issue_attempt_id"].as_str()
                == Some(request_id)
                || raw["request_id"].as_str() == Some(request_id);
            if matches_meta {
                return Ok(Some(self.get_card(&id).await?));
            }
        }
        Ok(None)
    }

    /// Issues a non-personalized virtual commercial card with a $0 `ALL_TIME`
    /// USD limit (`POST /api/v1/issuing/cards/create`). Uses `request_id` for
    /// idempotency; on a duplicate `request_id`, looks up and adopts the
    /// existing card instead of creating a second.
    pub async fn create_card(
        &self,
        request_id: &str,
        cardholder_id: &str,
        created_by: &str,
        nickname: &str,
        vendor_id: &str,
    ) -> Result<ManagedCard, BankError> {
        let body = json!({
            "request_id": request_id,
            "cardholder_id": cardholder_id,
            "created_by": created_by,
            "form_factor": "VIRTUAL",
            "is_personalized": false,
            "nick_name": nickname,
            "program": {
                "purpose": "COMMERCIAL"
            },
            "authorization_controls": {
                "allowed_transaction_count": "MULTIPLE",
                "transaction_limits": {
                    "currency": ISSUING_CURRENCY,
                    "limits": [
                        {
                            "amount": 0,
                            "interval": "ALL_TIME"
                        }
                    ]
                }
            },
            "metadata": {
                "payvy_issue_attempt_id": request_id,
                "payvy_vendor_id": vendor_id
            }
        });
        let url = self.url("/issuing/cards/create", &[])?;
        let (status, resp) = self.request(reqwest::Method::POST, url, Some(body)).await?;
        let card_id = if (200..300).contains(&status) {
            resp["card_id"]
                .as_str()
                .or_else(|| resp["id"].as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    BankError::Unclear("Airwallex did not return the created card id".into())
                })?
                .to_owned()
        } else {
            let code = resp["code"].as_str().unwrap_or("");
            if matches!(code, "request_id_duplicate" | "duplicate_request") {
                return match self
                    .find_card_by_request_id(request_id, cardholder_id)
                    .await?
                {
                    Some(existing) => Ok(existing),
                    None => Err(BankError::Unclear(
                        "Airwallex said this request_id was already used, but the card could not be found".into(),
                    )),
                };
            }
            return Err(self.error_from(status, &resp));
        };
        let managed = self.get_card(&card_id).await?;
        if managed.holder_id != cardholder_id
            || managed.limit
                != (CardLimit {
                    amount_cents: 0,
                    interval: LimitInterval::AllTime,
                })
            || managed.card.status != "active"
        {
            return Err(BankError::Unclear(
                "Airwallex did not confirm the requested card settings".into(),
            ));
        }
        Ok(managed)
    }

    /// Sets the card's single `ALL_TIME` USD limit (`POST /api/v1/issuing/cards/{id}/update`)
    /// and re-reads the card and `/limits` to confirm both the applied limit and
    /// remaining spendable room.
    pub async fn set_card_limit(
        &self,
        card_id: &str,
        amount_cents: i64,
    ) -> Result<ManagedCard, BankError> {
        if amount_cents < 0 {
            return Err(BankError::Refused(
                "A card limit must be nonnegative".into(),
            ));
        }
        let amount = decimal_json_number(amount_cents)?;
        let url = self.url(&format!("/issuing/cards/{}/update", path_id(card_id)?), &[])?;
        let payload = json!({
            "authorization_controls": {
                "allowed_transaction_count": "MULTIPLE",
                "transaction_limits": {
                    "currency": ISSUING_CURRENCY,
                    "limits": [
                        {
                            "amount": amount,
                            "interval": "ALL_TIME"
                        }
                    ]
                }
            }
        });
        let (status, resp) = self
            .request(reqwest::Method::POST, url, Some(payload))
            .await?;
        if !(200..300).contains(&status) {
            return Err(self.error_from(status, &resp));
        }
        let updated = self.get_card(card_id).await?;
        let desired = CardLimit {
            amount_cents,
            interval: LimitInterval::AllTime,
        };
        if updated.limit != desired {
            return Err(BankError::Unclear(
                "Airwallex did not confirm the requested card limit".into(),
            ));
        }
        Ok(updated)
    }

    /// Reads card transactions (`GET /api/v1/issuing/card_transactions`) for one
    /// card since `from_created_at`, folding debit entries by `lifecycle_id` so
    /// each purchase lifecycle yields one [`CardTransaction`] and each refund
    /// (`CREDIT`) stays distinct.
    pub async fn card_transactions(
        &self,
        card_id: &str,
        from_created_at: Option<&str>,
    ) -> Result<Vec<CardTransaction>, BankError> {
        let mut folded: HashMap<String, (CardTransaction, String)> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();

        for _ in 0..50 {
            let mut params: Vec<(&str, String)> =
                vec![("card_id", card_id.to_owned()), ("page_size", "100".into())];
            if let Some(since) = from_created_at.filter(|s| !s.is_empty()) {
                params.push(("from_created_at", since.to_owned()));
            }
            if let Some(page) = &cursor {
                params.push(("page", page.clone()));
            }
            let body = self
                .get_ok(self.url("/issuing/card_transactions", &params)?)
                .await?;
            let items = body["items"].as_array().ok_or_else(|| {
                BankError::Unclear("Airwallex returned an unknown card transactions shape".into())
            })?;
            for item in items {
                let Some((key, _is_credit, txn, updated_at)) =
                    parse_card_transaction_row(item, card_id)
                else {
                    continue;
                };
                match folded.get_mut(&key) {
                    None => {
                        order.push(key.clone());
                        folded.insert(key, (txn, updated_at));
                    }
                    Some((existing, existing_updated)) => {
                        let new_rank = status_rank(&txn.status);
                        let old_rank = status_rank(&existing.status);
                        let earliest_created = if txn.created_at < existing.created_at {
                            txn.created_at.clone()
                        } else {
                            existing.created_at.clone()
                        };
                        if new_rank > old_rank
                            || (new_rank == old_rank && updated_at >= *existing_updated)
                        {
                            *existing = CardTransaction {
                                created_at: earliest_created,
                                counterparty: txn
                                    .counterparty
                                    .or_else(|| existing.counterparty.clone()),
                                ..txn
                            };
                            *existing_updated = updated_at;
                        } else {
                            existing.created_at = earliest_created;
                        }
                    }
                }
            }
            match body["page_after"].as_str().filter(|s| !s.is_empty()) {
                Some(next) if seen_cursors.insert(next.to_owned()) => {
                    cursor = Some(next.to_owned());
                }
                _ => break,
            }
        }

        Ok(order
            .into_iter()
            .filter_map(|k| folded.remove(&k).map(|(t, _)| t))
            .collect())
    }
}
