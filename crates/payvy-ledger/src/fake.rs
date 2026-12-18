//! An in-memory ledger for tests. It records each call and returns the next
//! scripted result, or a new id when the script is empty.
//!
//! A key that was already accepted returns that id only when the body matches.
//! A different body is a conflict. Voiding an unknown id is a conflict;
//! voiding an already-voided id succeeds without another reversal. The same
//! attached file name and bytes return the same file id.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use super::{
    BillBody, Capabilities, Catalog, Code, Ledger, LedgerError, PaymentBody, Posted, Provider,
    body_hash,
};

#[derive(Clone)]
struct Remembered {
    hash: String,
    id: String,
    voided: bool,
    bill_external_id: String,
    cents: i128,
    bill_adjustment: bool,
}

#[derive(Clone, Default)]
struct Inner {
    script: VecDeque<Result<(), LedgerError>>,
    calls: Vec<String>,
    ids: HashMap<String, Remembered>,
    /// `(bill external id, file name)` → `(file id, bytes hash)`.
    files: HashMap<(String, String), (String, String)>,
    next_bill: u64,
    next_payment: u64,
    next_file: u64,
    catalog: Option<Catalog>,
    last_bill: Option<BillBody>,
    last_payment: Option<PaymentBody>,
}

/// Shared by a test and the server. `script_err` queues the next refusal.
#[derive(Clone, Default)]
pub struct FakeLedger {
    inner: Arc<Mutex<Inner>>,
}

impl FakeLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// The next call fails with this error. Later calls are unchanged.
    pub fn script_err(&self, error: LedgerError) {
        self.inner
            .lock()
            .expect("fake ledger")
            .script
            .push_back(Err(error));
    }

    /// Holds a place so a later [`Self::script_err`] hits a later call.
    #[cfg(test)]
    pub(crate) fn script_ok(&self) {
        self.inner
            .lock()
            .expect("fake ledger")
            .script
            .push_back(Ok(()));
    }

    /// What [`Ledger::catalog`] returns. Without one, reading it is refused.
    pub fn set_catalog(&self, catalog: Catalog) {
        self.inner.lock().expect("fake ledger").catalog = Some(catalog);
    }

    pub fn open_balance_cents(&self, bill_external_id: &str) -> i128 {
        let inner = self.inner.lock().expect("fake ledger");
        inner
            .ids
            .values()
            .filter(|row| row.bill_external_id == bill_external_id && !row.voided)
            .map(|row| row.cents)
            .sum()
    }

    pub fn calls(&self) -> Vec<String> {
        self.inner.lock().expect("fake ledger").calls.clone()
    }

    pub fn last_bill(&self) -> Option<BillBody> {
        self.inner.lock().expect("fake ledger").last_bill.clone()
    }

    pub fn last_payment(&self) -> Option<PaymentBody> {
        self.inner.lock().expect("fake ledger").last_payment.clone()
    }
}

impl FakeLedger {
    fn take(&self, call: String) -> Result<(), LedgerError> {
        let mut inner = self.inner.lock().expect("fake ledger");
        inner.calls.push(call);
        match inner.script.pop_front() {
            Some(result) => result,
            None => Ok(()),
        }
    }

    /// Same key and same body return the first id. A different body is refused
    /// and does not return that id. A scripted error is taken before this runs,
    /// so a refused call does not store the body.
    fn remember(
        &self,
        key: &str,
        hash: &str,
        bill: Option<&str>,
        cents: i128,
        bill_adjustment: bool,
        mint: &mut dyn FnMut(&mut Inner) -> String,
    ) -> Result<String, LedgerError> {
        let mut inner = self.inner.lock().expect("fake ledger");
        if let Some(found) = inner.ids.get(key) {
            if found.voided {
                return Err(LedgerError::new(
                    Code::Conflict,
                    "this ledger record has been voided",
                ));
            }
            if found.hash == hash {
                return Ok(found.id.clone());
            }
            return Err(LedgerError::new(
                Code::Conflict,
                "this key was already posted with a different body",
            ));
        }
        if bill_adjustment
            && !inner
                .ids
                .values()
                .any(|r| Some(r.id.as_str()) == bill && !r.voided)
        {
            return Err(LedgerError::new(
                Code::BillNotPosted,
                "the bill is not in the ledger",
            ));
        }
        let id = mint(&mut inner);
        inner.ids.insert(
            key.to_owned(),
            Remembered {
                hash: hash.to_owned(),
                id: id.clone(),
                voided: false,
                bill_external_id: bill.unwrap_or(&id).to_owned(),
                cents,
                bill_adjustment,
            },
        );
        Ok(id)
    }

    fn mark_voided(&self, external_id: &str) -> Result<(), LedgerError> {
        let mut inner = self.inner.lock().expect("fake ledger");
        let Some(found) = inner.ids.values_mut().find(|row| row.id == external_id) else {
            return Err(LedgerError::new(
                Code::Conflict,
                format!("unknown ledger id {external_id}"),
            ));
        };
        found.voided = true;
        for adjustment in inner
            .ids
            .values_mut()
            .filter(|r| r.bill_adjustment && r.bill_external_id == external_id)
        {
            adjustment.voided = true;
        }
        Ok(())
    }

    fn minor_units(amount: &str) -> Result<i128, LedgerError> {
        match amount.split_once('.') {
            Some((whole, fraction)) if matches!(fraction.len(), 2 | 3) => {
                format!("{whole}{fraction}")
                    .parse()
                    .map_err(|_| LedgerError::new(Code::MissingField, "invalid amount"))
            }
            Some(_) => Err(LedgerError::new(
                Code::MissingField,
                "expected a valid decimal amount",
            )),
            None => amount
                .parse()
                .map_err(|_| LedgerError::new(Code::MissingField, "invalid amount")),
        }
    }

    async fn do_post_bill(&self, body: &BillBody) -> Result<Posted, LedgerError> {
        self.take(format!("post_bill {}", body.external_key))?;
        let hash = body_hash(body);
        let key = body.external_key.clone();
        let amount: i128 = body
            .lines
            .iter()
            .map(|line| Self::minor_units(&line.amount))
            .sum::<Result<_, _>>()?;
        let external_id = self.remember(&key, &hash, None, amount, false, &mut |inner| {
            inner.next_bill += 1;
            format!("fake-bill-{}", inner.next_bill)
        })?;
        self.inner.lock().expect("fake ledger").last_bill = Some(body.clone());
        Ok(Posted {
            external_id,
            external_key: key,
        })
    }

    async fn do_post_payment(&self, body: &PaymentBody) -> Result<Posted, LedgerError> {
        self.take(format!("post_payment {}", body.external_key))?;
        let hash = body_hash(body);
        let key = body.external_key.clone();
        let paid = Self::minor_units(&body.amount)?;
        let external_id = self.remember(
            &key,
            &hash,
            Some(&body.bill_external_id),
            -paid,
            false,
            &mut |inner| {
                inner.next_payment += 1;
                format!("fake-payment-{}", inner.next_payment)
            },
        )?;
        self.inner.lock().expect("fake ledger").last_payment = Some(body.clone());
        Ok(Posted {
            external_id,
            external_key: key,
        })
    }

    async fn do_void_bill(&self, external_id: &str) -> Result<(), LedgerError> {
        self.take(format!("void_bill {external_id}"))?;
        self.mark_voided(external_id)
    }

    async fn do_void_payment(&self, external_id: &str) -> Result<(), LedgerError> {
        self.take(format!("void_payment {external_id}"))?;
        self.mark_voided(external_id)
    }

    async fn do_attach_file(
        &self,
        bill_external_id: &str,
        name: &str,
        bytes: &[u8],
    ) -> Result<String, LedgerError> {
        self.take(format!("attach_file {bill_external_id} {name}"))?;
        let digest = hex::encode(Sha256::digest(bytes));
        let mut inner = self.inner.lock().expect("fake ledger");
        let key = (bill_external_id.to_owned(), name.to_owned());
        if let Some((id, hash)) = inner.files.get(&key) {
            if hash == &digest {
                return Ok(id.clone());
            }
            return Err(LedgerError::new(
                Code::Conflict,
                format!("file {name} was already attached with different bytes"),
            ));
        }
        inner.next_file += 1;
        let id = format!("fake-file-{}", inner.next_file);
        inner.files.insert(key, (id.clone(), digest));
        Ok(id)
    }
}

impl Ledger for FakeLedger {
    fn capabilities(&self) -> Capabilities {
        Provider::Netsuite.capabilities()
    }

    fn post_bill<'a>(
        &'a self,
        body: &'a BillBody,
    ) -> Pin<Box<dyn Future<Output = Result<Posted, LedgerError>> + Send + 'a>> {
        Box::pin(self.do_post_bill(body))
    }

    fn post_credit_adjustment<'a>(
        &'a self,
        body: &'a super::CreditAdjustment,
    ) -> Pin<Box<dyn Future<Output = Result<Posted, LedgerError>> + Send + 'a>> {
        Box::pin(async move {
            self.take(format!("post_credit_adjustment {}", body.external_key))?;
            let cents: i128 = body
                .credits
                .iter()
                .map(|c| i128::from(c.amount_cents))
                .sum();
            let key = &body.external_key;
            let external_id = self.remember(
                key,
                &body_hash(body),
                Some(&body.bill_external_id),
                -cents,
                true,
                &mut |_| format!("fake-adjustment-{key}"),
            )?;
            Ok(Posted {
                external_id,
                external_key: key.clone(),
            })
        })
    }

    fn post_payment<'a>(
        &'a self,
        body: &'a PaymentBody,
    ) -> Pin<Box<dyn Future<Output = Result<Posted, LedgerError>> + Send + 'a>> {
        Box::pin(self.do_post_payment(body))
    }

    fn set_document_link<'a>(
        &'a self,
        bill_external_key: &'a str,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>> {
        Box::pin(async move {
            self.take(format!("set_document_link {bill_external_key} {url}"))?;
            Ok(())
        })
    }

    fn set_bank_reference<'a>(
        &'a self,
        payment_external_key: &'a str,
        _payment_external_id: Option<&'a str>,
        reference: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>> {
        Box::pin(async move {
            self.take(format!(
                "set_bank_reference {payment_external_key} {reference}"
            ))?;
            Ok(())
        })
    }

    fn void_credit_adjustment<'a>(
        &'a self,
        external_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>> {
        Box::pin(async move {
            self.take(format!("void_credit_adjustment {external_id}"))?;
            self.mark_voided(external_id)
        })
    }

    fn void_bill<'a>(
        &'a self,
        external_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>> {
        Box::pin(self.do_void_bill(external_id))
    }

    fn void_payment<'a>(
        &'a self,
        external_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>> {
        Box::pin(self.do_void_payment(external_id))
    }

    fn attach_file<'a>(
        &'a self,
        bill_external_id: &'a str,
        name: &'a str,
        bytes: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<String, LedgerError>> + Send + 'a>> {
        Box::pin(self.do_attach_file(bill_external_id, name, bytes))
    }

    fn catalog<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Catalog, LedgerError>> + Send + 'a>> {
        Box::pin(async move {
            self.take("catalog".into())?;
            self.inner
                .lock()
                .expect("fake ledger")
                .catalog
                .clone()
                .ok_or_else(|| LedgerError::new(Code::NeedsAuth, "no catalog in the fake ledger"))
        })
    }
}
