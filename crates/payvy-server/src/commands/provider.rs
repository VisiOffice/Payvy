//! Which bank a connection is, and what Payvy does through it.
//!
//! A `bank_connections` row names its provider as a string. Everything that
//! depends on the provider asks [`Provider`] instead of comparing that string:
//! [`Provider::can`] is the one table of what each bank does, and
//! [`Provider::require`] is the one place a command a bank can't do is
//! refused, with the same "… is not supported by <bank>" error everywhere.
//!
//! Where a command does something different per bank, it matches on
//! `Provider` with every variant named (never `_`), so a new bank is a
//! compile error at every place it has to answer: add the variant here, its
//! row in `can`, then its client calls in each arm the compiler points at.

use payvy_store::BankConnection;

use super::CommandError;

/// A bank Payvy connects to. One per `bank_connections.provider` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Provider {
    /// Pays bills through its API; also payees, invitations, cards, webhooks.
    Mercury,
    /// Read-only: accounts and transactions. Sits beside the paying bank.
    Rho,
    /// Setup only (`mode: setup`): payee mapping, no payments yet.
    Ramp,
    /// NACHA file export: a person uploads the file to their bank.
    Nacha,
    /// Pays from the company's USD wallet (ACH, Fedwire, FedNow, paper
    /// check) and also reads balances and transactions. A paying
    /// connection, not a read-only one.
    Airwallex,
}

/// Something Payvy does through a bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Capability {
    /// `bank.accounts`: balances, live from the bank.
    ReadAccounts,
    /// `bank.transactions`: what moved, live from the bank.
    ReadTransactions,
    /// `bank.recipients`, `vendor.propose_payee`: payees the bank already has.
    ListPayees,
    /// `vendor.create_recipient`: typed bank details sent to the bank.
    CreatePayees,
    /// `vendor.invite_payee`: the bank asks the vendor for their details.
    InvitePayees,
    /// `bill.release`, `bill.release_together`, `bill.auto_pay`: send a payment.
    Pay,
    /// `payment.refresh`, `payment.recheck`, the payment checker.
    PaymentStatus,
    /// The bank tells Payvy about payments as they happen.
    Webhooks,
    /// Cards on file: link, issue, read charges, set limits.
    Cards,
    /// `bank.replace_token`: swap the API token on the same connection.
    ReplaceToken,
    /// `nacha.*`: payees and payments by exported file.
    ExportFiles,
}

impl Capability {
    fn doing(self) -> &'static str {
        match self {
            Capability::ReadAccounts => "Reading accounts",
            Capability::ReadTransactions => "Reading transactions",
            Capability::ListPayees => "Choosing a payee from the bank's recipients",
            Capability::CreatePayees => "Creating recipients",
            Capability::InvitePayees => "Inviting a vendor to enter payment details",
            Capability::Pay => "Sending a payment from Payvy",
            Capability::PaymentStatus => "Checking a payment with the bank",
            Capability::Webhooks => "Payment updates from the bank",
            Capability::Cards => "Cards on file",
            Capability::ReplaceToken => "Replacing the API token",
            Capability::ExportFiles => "NACHA file export",
        }
    }

    /// Setting up who is paid is something the caller asked for wrongly
    /// (invalid input); the rest conflicts with the bank that is connected.
    /// These are the codes the commands answered with before this table.
    fn refusal(self, message: String) -> CommandError {
        match self {
            Capability::ListPayees
            | Capability::CreatePayees
            | Capability::InvitePayees
            | Capability::ReplaceToken => CommandError::Invalid(message),
            Capability::ReadAccounts
            | Capability::ReadTransactions
            | Capability::Pay
            | Capability::PaymentStatus
            | Capability::Webhooks
            | Capability::Cards
            | Capability::ExportFiles => CommandError::Conflict(message),
        }
    }
}

impl Provider {
    pub(crate) const ALL: [Provider; 5] = [
        Provider::Mercury,
        Provider::Rho,
        Provider::Ramp,
        Provider::Nacha,
        Provider::Airwallex,
    ];

    /// The stored and API name (`bank_connections.provider`, `bank.connect`).
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Provider::Mercury => "mercury",
            Provider::Rho => "rho",
            Provider::Ramp => "ramp",
            Provider::Nacha => "nacha",
            Provider::Airwallex => "airwallex",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Provider> {
        Provider::ALL.into_iter().find(|p| p.as_str() == s)
    }

    /// The provider of a stored connection. The database allows only the
    /// names above, so an unknown one is a bug, never a user's mistake.
    pub(crate) fn of(c: &BankConnection) -> Result<Provider, CommandError> {
        Provider::parse(&c.provider).ok_or_else(|| {
            anyhow::anyhow!(
                "bank connection {} has unknown provider {}",
                c.id,
                c.provider
            )
            .into()
        })
    }

    /// What people call it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Provider::Mercury => "Mercury",
            Provider::Rho => "Rho",
            Provider::Ramp => "Ramp",
            Provider::Nacha => "NACHA file export",
            Provider::Airwallex => "Airwallex",
        }
    }

    /// A read-only connection sits beside the paying bank (one per
    /// provider) instead of replacing it, and is stored with mode
    /// `read_only` so no pay path can pick it up.
    pub(crate) fn read_only(self) -> bool {
        match self {
            Provider::Rho => true,
            Provider::Mercury | Provider::Ramp | Provider::Nacha | Provider::Airwallex => false,
        }
    }

    /// What `bank.get` shows as the connection's `capability`.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Provider::Mercury | Provider::Nacha | Provider::Airwallex => "pay",
            Provider::Rho => "read_only",
            Provider::Ramp => "setup",
        }
    }

    /// The table: what Payvy does through each bank. Every other check
    /// reads it.
    pub(crate) fn can(self, what: Capability) -> bool {
        use Capability::*;
        match self {
            Provider::Mercury => matches!(
                what,
                ListPayees
                    | CreatePayees
                    | InvitePayees
                    | Pay
                    | PaymentStatus
                    | Webhooks
                    | Cards
                    | ReplaceToken
            ),
            Provider::Rho => matches!(what, ReadAccounts | ReadTransactions),
            // Setup only: no payment submission or auto-pay (#152).
            Provider::Ramp => matches!(what, ListPayees),
            Provider::Nacha => matches!(what, ExportFiles),
            // Beneficiaries are read, and created from details a person
            // types (#212); Airwallex has no invitation. Issuing supports
            // virtual cards on file (#270).
            Provider::Airwallex => matches!(
                what,
                ReadAccounts
                    | ReadTransactions
                    | ListPayees
                    | CreatePayees
                    | Pay
                    | PaymentStatus
                    | Cards
                    | ReplaceToken
            ),
        }
    }

    /// Refuses what this bank can't do, from this one place.
    pub(crate) fn require(self, what: Capability) -> Result<Provider, CommandError> {
        if self.can(what) {
            Ok(self)
        } else {
            Err(self.unsupported(what))
        }
    }

    /// The one error for something a bank doesn't do, with what to do
    /// instead where there is something.
    pub(crate) fn unsupported(self, what: Capability) -> CommandError {
        use Capability::*;
        let instead = match (self, what) {
            (Provider::Ramp, Pay | PaymentStatus) => {
                " Ramp payments are not enabled. Pay outside Payvy and use pay_elsewhere, or reconnect Mercury."
            }
            (Provider::Nacha, Pay) => {
                " NACHA connections pay by batch export, not single-bill release or automatic payment. Export a NACHA batch, or release with pay_elsewhere: true to pay outside Payvy."
            }
            (Provider::Nacha, PaymentStatus) => {
                " NACHA batch payments have no bank API; mark the batch paid or record a return instead."
            }
            (Provider::Nacha, ListPayees | CreatePayees | InvitePayees) => {
                " Add ACH bank details with nacha.recipient_create."
            }
            (Provider::Airwallex, InvitePayees) => {
                " Enter the vendor's bank details with vendor.create_recipient, or add the beneficiary in Airwallex and choose it with bank.recipients and vendor.propose_payee."
            }
            (_, ExportFiles) => " Connect a NACHA originator with bank.connect first.",
            (_, ReplaceToken) => " Reconnect this bank with bank.connect.",
            (_, ReadAccounts | ReadTransactions) => {
                " Connect a read-only bank such as Rho with bank.connect."
            }
            _ => "",
        };
        what.refusal(format!(
            "{} is not supported by {}.{instead}",
            what.doing(),
            self.name()
        ))
    }
}

/// The provider of `c`, refused unless it can do `what`.
pub(crate) fn require(c: &BankConnection, what: Capability) -> Result<Provider, CommandError> {
    Provider::of(c)?.require(what)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERY: [Capability; 11] = [
        Capability::ReadAccounts,
        Capability::ReadTransactions,
        Capability::ListPayees,
        Capability::CreatePayees,
        Capability::InvitePayees,
        Capability::Pay,
        Capability::PaymentStatus,
        Capability::Webhooks,
        Capability::Cards,
        Capability::ReplaceToken,
        Capability::ExportFiles,
    ];

    #[test]
    fn names_round_trip() {
        for p in Provider::ALL {
            assert_eq!(Provider::parse(p.as_str()), Some(p));
        }
        assert_eq!(Provider::parse("Mercury"), None);
        assert_eq!(Provider::parse("brex"), None);
    }

    #[test]
    fn mercury_and_airwallex_pay_through_an_api() {
        let paying: Vec<_> = Provider::ALL
            .into_iter()
            .filter(|p| p.can(Capability::Pay))
            .collect();
        assert_eq!(paying, [Provider::Mercury, Provider::Airwallex]);
        // Airwallex pays, reads and creates payees from typed details,
        // but has no invitation.
        let airwallex: Vec<_> = EVERY
            .into_iter()
            .filter(|w| Provider::Airwallex.can(*w))
            .collect();
        assert!(airwallex.contains(&Capability::CreatePayees));
        assert!(!airwallex.contains(&Capability::InvitePayees));
        assert!(airwallex.contains(&Capability::ReadTransactions));
        assert!(airwallex.contains(&Capability::Cards));
        assert!(!Provider::Airwallex.read_only());
        // Rho never pays, holds payees or replaces the paying bank.
        for what in EVERY {
            assert_eq!(
                Provider::Rho.can(what),
                matches!(
                    what,
                    Capability::ReadAccounts | Capability::ReadTransactions
                ),
                "{what:?}"
            );
        }
        assert!(Provider::Rho.read_only());
        // Ramp is setup only.
        let ramp: Vec<_> = EVERY
            .into_iter()
            .filter(|w| Provider::Ramp.can(*w))
            .collect();
        assert_eq!(ramp, [Capability::ListPayees]);
        let nacha: Vec<_> = EVERY
            .into_iter()
            .filter(|w| Provider::Nacha.can(*w))
            .collect();
        assert_eq!(nacha, [Capability::ExportFiles]);
    }

    #[test]
    fn a_refusal_names_the_bank_and_keeps_the_guidance_the_app_reads() {
        let e = Provider::Ramp.require(Capability::Pay).unwrap_err();
        assert!(matches!(e, CommandError::Conflict(_)));
        let m = e.to_string();
        assert!(m.contains("not supported by Ramp"), "{m}");
        assert!(m.contains("Ramp payments are not enabled"), "{m}");
        let m = Provider::Nacha.unsupported(Capability::Pay).to_string();
        assert!(m.contains("NACHA connections pay by batch export"), "{m}");
        assert!(matches!(
            Provider::Nacha.unsupported(Capability::ListPayees),
            CommandError::Invalid(_)
        ));
        for p in Provider::ALL {
            for what in EVERY {
                assert_eq!(p.require(what).is_ok(), p.can(what));
            }
        }
    }
}
