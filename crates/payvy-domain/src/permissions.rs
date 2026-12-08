//! Company roles are additive. They authorize a command, never bypass its
//! workflow, person-only gate, separation of duties, or confirmation.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Admin,
    ApClerk,
    Approver,
    PaymentReleaser,
    /// Starts requests and sees only the vendors and requests that are theirs.
    /// Alone it grants no company-wide read access, so IT, security or legal
    /// reviewers can be named on a request step without seeing bills or banks.
    VendorOwner,
}
impl Role {
    pub const ALL: [Self; 5] = [
        Self::Admin,
        Self::ApClerk,
        Self::Approver,
        Self::PaymentReleaser,
        Self::VendorOwner,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::ApClerk => "ap_clerk",
            Self::Approver => "approver",
            Self::PaymentReleaser => "payment_releaser",
            Self::VendorOwner => "vendor_owner",
        }
    }
    /// Whether the role reads company-wide (bills, documents, every vendor).
    pub fn reads_company(self) -> bool {
        !matches!(self, Self::VendorOwner)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Read,
    /// Requests: start one, follow your own, review a step you're named on.
    /// Every role has it; what a caller sees is scoped by the command.
    Request,
    Prepare,
    Approve,
    Pay,
    Admin,
    /// Vendor portal commands (`portal.*`): run only by a signed-in vendor
    /// contact, never by a company role, an agent or the operator. No role
    /// grants it, Admin included.
    Portal,
}
impl Permission {
    pub fn allows(self, roles: &[Role]) -> bool {
        if self == Self::Portal {
            return false;
        }
        if roles.contains(&Role::Admin) {
            return true;
        }
        match self {
            Self::Read => roles.iter().any(|r| r.reads_company()),
            Self::Request => !roles.is_empty(),
            Self::Prepare => roles.contains(&Role::ApClerk),
            Self::Approve => roles.contains(&Role::Approver),
            Self::Pay => roles.contains(&Role::PaymentReleaser),
            Self::Admin | Self::Portal => false,
        }
    }
    /// Every role that grants this permission on its own.
    pub fn granting_roles(self) -> Vec<Role> {
        Role::ALL
            .into_iter()
            .filter(|&r| self.allows(&[r]))
            .collect()
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Read => "company access",
            Self::Request => "any role",
            Self::Prepare => "AP clerk",
            Self::Approve => "Approver",
            Self::Pay => "Payment releaser",
            Self::Admin => "Admin",
            Self::Portal => "vendor contact",
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roles_combine_without_granting_administration() {
        let both = [Role::Approver, Role::PaymentReleaser];
        assert!(Permission::Approve.allows(&both));
        assert!(Permission::Pay.allows(&both));
        assert!(!Permission::Admin.allows(&both));
        assert!(!Permission::Prepare.allows(&both));
        assert!(!Permission::Read.allows(&[]));
        for p in [
            Permission::Read,
            Permission::Request,
            Permission::Prepare,
            Permission::Approve,
            Permission::Pay,
            Permission::Admin,
        ] {
            assert!(p.allows(&[Role::Admin]));
        }
    }

    #[test]
    fn no_company_role_grants_the_vendor_portal() {
        assert!(!Permission::Portal.allows(&Role::ALL));
        assert!(Permission::Portal.granting_roles().is_empty());
    }

    #[test]
    fn a_vendor_owner_alone_requests_but_never_reads_the_company() {
        let owner = [Role::VendorOwner];
        assert!(Permission::Request.allows(&owner));
        for p in [
            Permission::Read,
            Permission::Prepare,
            Permission::Approve,
            Permission::Pay,
            Permission::Admin,
        ] {
            assert!(!p.allows(&owner), "{p:?}");
        }
        for r in [
            Role::Admin,
            Role::ApClerk,
            Role::Approver,
            Role::PaymentReleaser,
        ] {
            assert!(Permission::Read.allows(&[r]), "{r:?}");
            assert!(Permission::Request.allows(&[r]), "{r:?}");
            assert!(
                Permission::Read.allows(&[r, Role::VendorOwner]),
                "{r:?} + owner"
            );
        }
        assert!(!Permission::Request.allows(&[]));
    }
}
