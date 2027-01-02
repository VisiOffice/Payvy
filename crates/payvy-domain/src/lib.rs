//! Payvy's rules, with no I/O: the command registry, bills and vendor
//! workflows. Everything here is deterministic; the server supplies `now`.

pub mod ai_usage;
pub mod bills;
pub mod calendar;
pub mod cards;
pub mod commands;
pub mod currency;
pub mod custom_fields;
pub mod directory;
pub mod documents;
pub mod duties;
pub mod email;
pub mod extraction;
pub mod invoice_evidence;
pub mod invoice_review;
pub mod nacha;
pub mod pages;
pub mod permissions;
pub mod portal_invoice;
pub mod portal_payee;
pub mod portal_payment;
pub mod portal_upload;
pub mod purchase_orders;
pub mod quantity;
pub mod requests;
pub mod toolsets;
pub mod vendor_documents;
pub mod vendor_groups;
pub mod vendor_markers;
pub mod webhooks;
pub mod workflow;
pub mod workflow_rules;

/// Money is integer cents, always.
pub type Cents = i64;
pub mod sites;
