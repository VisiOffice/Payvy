//! Unified card provider seam across card-issuing banks (Mercury, Airwallex).
//!
//! Server card commands talk to [`CardClient`] instead of provider-specific
//! clients directly. Provider wire shapes stay inside each adapter.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::airwallex::Airwallex;
use crate::mercury_cards::{CardKind, ControlledCard, Interval, SpendLimit};
use crate::{BankError, Card, CardTransaction, Mercury};

/// Limit interval across card providers.
///
/// Mercury uses `Daily`, `Weekly`, `Monthly` or `Yearly` (rolling windows);
/// Airwallex per-bill cards use `AllTime` (lifetime net spend).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitInterval {
    PerTransaction,
    Daily,
    Weekly,
    Monthly,
    Quarterly,
    Yearly,
    AllTime,
}

impl LimitInterval {
    pub fn as_str(self) -> &'static str {
        match self {
            LimitInterval::PerTransaction => "per_transaction",
            LimitInterval::Daily => "daily",
            LimitInterval::Weekly => "weekly",
            LimitInterval::Monthly => "monthly",
            LimitInterval::Quarterly => "quarterly",
            LimitInterval::Yearly => "yearly",
            LimitInterval::AllTime => "all_time",
        }
    }

    pub fn from_mercury(interval: Interval) -> Self {
        match interval {
            Interval::Daily => LimitInterval::Daily,
            Interval::Weekly => LimitInterval::Weekly,
            Interval::Monthly => LimitInterval::Monthly,
            Interval::Yearly => LimitInterval::Yearly,
        }
    }

    pub fn to_mercury(self) -> Result<Interval, BankError> {
        match self {
            LimitInterval::Daily => Ok(Interval::Daily),
            LimitInterval::Weekly => Ok(Interval::Weekly),
            LimitInterval::Monthly => Ok(Interval::Monthly),
            LimitInterval::Yearly => Ok(Interval::Yearly),
            LimitInterval::PerTransaction | LimitInterval::Quarterly | LimitInterval::AllTime => {
                Err(BankError::Refused(format!(
                    "Mercury does not support a {} card limit interval",
                    self.as_str()
                )))
            }
        }
    }
}

/// Absolute spending limit on a card. Serializes with camelCase keys
/// (`amountCents`, `interval`) to stay wire-compatible with existing events
/// and UI payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardLimit {
    pub amount_cents: i64,
    pub interval: LimitInterval,
}

impl From<SpendLimit> for CardLimit {
    fn from(s: SpendLimit) -> Self {
        Self {
            amount_cents: s.amount_cents,
            interval: LimitInterval::from_mercury(s.interval),
        }
    }
}

/// What the bank currently reports for a card's limit and remaining room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardRoom {
    pub limit: CardLimit,
    /// Remaining spend room reported directly by the bank when available
    /// (Airwallex `/limits` returns it; Mercury does not).
    pub remaining_cents: Option<i64>,
}

/// A manageable virtual card returned by get/create/set-limit calls.
#[derive(Debug, Clone)]
pub struct ManagedCard {
    pub card: Card,
    pub limit: CardLimit,
    pub remaining_cents: Option<i64>,
    pub holder_id: String,
    pub account_id: Option<String>,
    pub kind: Option<CardKind>,
}

impl From<ControlledCard> for ManagedCard {
    fn from(c: ControlledCard) -> Self {
        Self {
            card: c.card,
            limit: c.limit.into(),
            remaining_cents: None,
            holder_id: c.holder.to_string(),
            account_id: Some(c.account_id.to_string()),
            kind: Some(c.kind),
        }
    }
}

/// Provider-specific parameters for issuing a new virtual card.
pub enum CreateCardRequest<'a> {
    Mercury {
        holder: Uuid,
        kind: CardKind,
        account: Option<Uuid>,
        nickname: &'a str,
    },
    Airwallex {
        /// Deterministic idempotency key (the issue attempt UUID).
        request_id: &'a str,
        cardholder_id: &'a str,
        created_by: &'a str,
        nickname: &'a str,
        vendor_id: &'a str,
    },
}

/// One card client shape covering every card-issuing provider.
pub enum CardClient {
    Mercury(Mercury),
    Airwallex(Arc<Airwallex>),
}

impl CardClient {
    /// The limit interval Payvy manages for per-bill funded cards on this bank.
    pub fn per_bill_interval(&self) -> LimitInterval {
        match self {
            CardClient::Mercury(_) => LimitInterval::Yearly,
            CardClient::Airwallex(_) => LimitInterval::AllTime,
        }
    }

    pub async fn list_cards(&self) -> Result<Vec<Card>, BankError> {
        match self {
            CardClient::Mercury(m) => m.cards().await,
            CardClient::Airwallex(a) => a.list_cards().await,
        }
    }

    pub async fn create_card(&self, req: CreateCardRequest<'_>) -> Result<ManagedCard, BankError> {
        match (self, req) {
            (
                CardClient::Mercury(m),
                CreateCardRequest::Mercury {
                    holder,
                    kind,
                    account,
                    nickname,
                },
            ) => Ok(m.create_card(holder, kind, account, nickname).await?.into()),
            (
                CardClient::Airwallex(a),
                CreateCardRequest::Airwallex {
                    request_id,
                    cardholder_id,
                    created_by,
                    nickname,
                    vendor_id,
                },
            ) => {
                a.create_card(request_id, cardholder_id, created_by, nickname, vendor_id)
                    .await
            }
            _ => Err(BankError::Refused(
                "card issuance parameters do not match the bank connection".into(),
            )),
        }
    }

    pub async fn get_card(&self, card_id: &str) -> Result<ManagedCard, BankError> {
        match self {
            CardClient::Mercury(m) => Ok(m.get_card(card_id).await?.into()),
            CardClient::Airwallex(a) => a.get_card(card_id).await,
        }
    }

    pub async fn set_card_limit(
        &self,
        card_id: &str,
        limit: CardLimit,
    ) -> Result<ManagedCard, BankError> {
        match self {
            CardClient::Mercury(m) => {
                let spend = SpendLimit {
                    amount_cents: limit.amount_cents,
                    interval: limit.interval.to_mercury()?,
                };
                Ok(m.set_card_limit(card_id, spend).await?.into())
            }
            CardClient::Airwallex(a) => {
                if limit.interval != LimitInterval::AllTime {
                    return Err(BankError::Refused(
                        "Airwallex per-bill cards use an all_time limit".into(),
                    ));
                }
                a.set_card_limit(card_id, limit.amount_cents).await
            }
        }
    }

    /// Reads the card's current limit and, when the provider reports it
    /// (Airwallex `/limits`), the remaining spendable room.
    pub async fn read_room(&self, card_id: &str) -> Result<CardRoom, BankError> {
        match self {
            CardClient::Mercury(m) => {
                let c = m.get_card(card_id).await?;
                Ok(CardRoom {
                    limit: c.limit.into(),
                    remaining_cents: None,
                })
            }
            CardClient::Airwallex(a) => a.card_limits(card_id).await,
        }
    }

    /// Lists card transactions created on or after `since`.
    ///
    /// Mercury expects a `YYYY-MM-DD` date string; Airwallex expects an
    /// optional ISO-8601 / RFC-3339 timestamp (`None` reads all history).
    pub async fn list_transactions(
        &self,
        card_ids: &[String],
        since: Option<&str>,
    ) -> Result<Vec<CardTransaction>, BankError> {
        if card_ids.is_empty() {
            return Ok(Vec::new());
        }
        match self {
            CardClient::Mercury(m) => {
                m.card_transactions(card_ids, since.unwrap_or("1970-01-01"))
                    .await
            }
            CardClient::Airwallex(a) => {
                let mut out = Vec::new();
                for card_id in card_ids {
                    out.extend(a.card_transactions(card_id, since).await?);
                }
                Ok(out)
            }
        }
    }
}
