//! Mercury virtual card controls. Provider payloads stay inside the adapter.
use super::{BankError, Card, Mercury};
use reqwest::RequestBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CardKind {
    Debit,
    Credit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interval {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpendLimit {
    pub amount_cents: i64,
    pub interval: Interval,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
pub struct CardHolder {
    pub user_id: Uuid,
    pub first_name: String,
    pub last_name: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CheckingAccount {
    pub id: Uuid,
    pub name: String,
    #[serde(skip_serializing)]
    kind: String,
    #[serde(skip_serializing)]
    status: String,
}

#[derive(Debug)]
pub struct ControlledCard {
    pub card: Card,
    pub holder: Uuid,
    pub account_id: Uuid,
    pub kind: CardKind,
    pub limit: SpendLimit,
}

impl ControlledCard {
    fn from_response(body: &Value) -> Result<Self, BankError> {
        let unclear =
            || BankError::Unclear("Mercury did not confirm a manageable virtual card".into());
        let card = Card::from_mercury(body).ok_or_else(unclear)?;
        // In budget mode a debit card can report a card limit that does not govern purchases.
        // Require Mercury to identify which control actually applies.
        if body["spendLimitType"] != "cardLimit"
            || body["isSingleUse"] != false
            || body["isAgentCard"] != false
            || card.card_type.as_deref() != Some("virtual")
            || !matches!(body["kind"].as_str(), Some("debit" | "credit"))
            || card.last_four.len() != 4
        {
            return Err(unclear());
        }
        let limit: SpendLimit =
            serde_json::from_value(body["spendLimit"].clone()).map_err(|_| unclear())?;
        if limit.amount_cents < 0 {
            return Err(unclear());
        }
        let holder = serde_json::from_value(body["userId"].clone()).map_err(|_| unclear())?;
        let account_id =
            serde_json::from_value(body["accountId"].clone()).map_err(|_| unclear())?;
        let kind = serde_json::from_value(body["kind"].clone()).map_err(|_| unclear())?;
        Ok(Self {
            card,
            limit,
            holder,
            account_id,
            kind,
        })
    }
}

impl Mercury {
    async fn card_call(&self, request: RequestBuilder) -> Result<Value, BankError> {
        let (status, body) = self
            .call(request)
            .await
            .map_err(|_| BankError::Unclear("Mercury did not confirm the card request".into()))?;
        if (200..300).contains(&status) {
            return Ok(body);
        }
        let message = format!("Mercury card API returned HTTP {status}");
        Err(match status {
            401 | 403 => BankError::Unauthorized(message),
            408 | 500..=599 => BankError::Unclear(message),
            400..=499 => BankError::Refused(message),
            _ => BankError::Unclear(message),
        })
    }

    async fn list_card_options<T: serde::de::DeserializeOwned>(
        &self,
        resource: &str,
    ) -> Result<Vec<T>, BankError> {
        let mut options = Vec::new();
        let mut cursor: Option<Uuid> = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            let mut request = self
                .card_http
                .get(format!("{}/{resource}", self.base))
                .query(&[("limit", "1000")]);
            if let Some(after) = cursor {
                request = request.query(&[("start_after", after)]);
            }
            let mut body = self.card_call(request).await?;
            let incomplete =
                || BankError::Unclear("Mercury returned an incomplete options list".into());
            let page = body
                .get("page")
                .and_then(Value::as_object)
                .ok_or_else(incomplete)?;
            cursor = page
                .get("nextPage")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()
                .map_err(|_| incomplete())?;
            let items: Vec<T> =
                serde_json::from_value(body[resource].take()).map_err(|_| incomplete())?;
            options.extend(items);
            match cursor {
                None => return Ok(options),
                Some(next) if seen.insert(next) => (),
                _ => return Err(BankError::Unclear("Mercury repeated a page".into())),
            }
        }
    }

    pub async fn list_card_holders(&self) -> Result<Vec<CardHolder>, BankError> {
        self.list_card_options("users").await
    }

    pub async fn card_checking_accounts(&self) -> Result<Vec<CheckingAccount>, BankError> {
        let accounts: Vec<CheckingAccount> = self.list_card_options("accounts").await?;
        Ok(accounts
            .into_iter()
            .filter(|a| a.status == "active" && a.kind == "checking")
            .collect())
    }

    /// Non-idempotent. The caller checkpoints its issue attempt before this POST.
    pub async fn create_card(
        &self,
        holder: Uuid,
        kind: CardKind,
        account: Option<Uuid>,
        nickname: &str,
    ) -> Result<ControlledCard, BankError> {
        if kind == CardKind::Debit && account.is_none() {
            return Err(BankError::Refused(
                "A debit card needs a checking account".into(),
            ));
        }
        let initial = SpendLimit {
            amount_cents: 0,
            interval: Interval::Yearly,
        };
        let mut input = json!({"type":"virtual","kind":kind,"userId":holder,"nickname":nickname,"spendLimit":initial});
        if let Some(id) = account {
            input["accountId"] = json!(id);
        }
        let body = self
            .card_call(
                self.card_http
                    .post(format!("{}/cards", self.base))
                    .json(&input),
            )
            .await?;
        let result = ControlledCard::from_response(&body)?;
        if result.limit != initial
            || body["kind"] != json!(kind)
            || body["userId"] != json!(holder)
            || account.is_some_and(|id| body["accountId"] != json!(id))
            || result.card.status != "active"
        {
            return Err(BankError::Unclear(
                "Mercury did not confirm the requested card settings".into(),
            ));
        }
        Ok(result)
    }

    fn card_url(&self, id: &str) -> Result<reqwest::Url, BankError> {
        let mut url = reqwest::Url::parse(&format!("{}/cards/", self.base))
            .map_err(|_| BankError::Refused("Invalid Mercury URL".into()))?;
        url.path_segments_mut()
            .map_err(|_| BankError::Refused("Invalid Mercury URL".into()))?
            .pop_if_empty()
            .push(id);
        Ok(url)
    }

    pub async fn get_card(&self, id: &str) -> Result<ControlledCard, BankError> {
        let body = self
            .card_call(self.card_http.get(self.card_url(id)?))
            .await?;
        let result = ControlledCard::from_response(&body)?;
        if result.card.id != id {
            return Err(BankError::Unclear(
                "Mercury returned a different card".into(),
            ));
        }
        Ok(result)
    }

    /// Call only after reading a different limit. Mercury rejects unchanged updates.
    pub async fn set_card_limit(
        &self,
        id: &str,
        limit: SpendLimit,
    ) -> Result<ControlledCard, BankError> {
        if limit.amount_cents < 0 {
            return Err(BankError::Refused(
                "A card limit must be nonnegative".into(),
            ));
        }
        let body = self
            .card_call(
                self.card_http
                    .post(self.card_url(id)?)
                    .json(&json!({"spendLimit":limit})),
            )
            .await?;
        let updated = ControlledCard::from_response(&body)?;
        if updated.card.id != id || updated.limit != limit {
            return Err(BankError::Unclear(
                "Mercury did not confirm the requested card limit".into(),
            ));
        }
        Ok(updated)
    }
}
