import type { ApprovalTurn } from '../approval';
import type { Workflow } from '../workflow';

export interface Bill {
  id: string;
  vendor_id: string;
  vendor_name: string;
  invoice_number: string;
  invoice_date: string;
  due_date: string | null;
  amount_cents: number;
  currency?: string;
  memo: string | null;
  state: string;
}

export interface BillItem {
  bill: Bill;
  progress: { status: string; waiting_on?: string[]; by?: string[]; reason?: string } | null;
  /** While it waits for approval: whether you can give it, and who else can. */
  approval?: ApprovalTurn;
  /** How many copies of this invoice have arrived (2+ shows “Sent N×”). */
  received_count?: number;
  /** A revised copy's amount while it awaits a person's decision. */
  pending_revision_amount_cents?: number | null;
  /** True when the bill has an open PO match suggestion waiting for a person. */
  has_po_suggestion?: boolean;
  vendor_has_unapplied_credit?: boolean;
  funding_state?: 'funded' | 'held' | 'partial' | 'none';
  /** look: waiting on someone other than you. */
  action: 'approve' | 'release' | 'look';
}

export interface Payee {
  id: string;
  vendor_id: string;
  recipient_name: string;
  method: string;
  destination: string;
  reason: string | null;
  proposed_by: string;
  origin: string;
  can_accept?: boolean;
  sole_approver?: boolean;
  change_notice_to?: string[];
  accept_refusal?: string;
  /** The vendor gave these details in the vendor portal (#184). */
  from_vendor_portal?: boolean;
  /** What to do before accepting details from the portal. */
  confirm_by_phone?: string;
  created_at: string;
}

/** Bank details a vendor gave in the vendor portal, sealed and held for a
 *  person (#184). Only the masked destination is ever shown. */
export interface PortalPaymentDetails {
  id: string;
  vendor_id: string;
  vendor_name: string;
  destination: string | null;
  last_four: string | null;
  submitted_at: string;
  expires_at: string | null;
  can_decline: boolean;
  /** Held details a person may accept: Airwallex then creates the beneficiary. */
  can_accept: boolean;
  /** Payvy's one attempt to create the beneficiary, if made (`unclear`: look in Airwallex). */
  create_attempt: string | null;
  next: string;
}

/** A vendor contact changed where the vendor is paid, with no person accepting it. */
export interface VendorPayeeChange {
  id: string;
  vendor_id: string;
  vendor_name: string;
  title: string;
  payee_id: string;
  changed_by: string;
  previous_last_four: string | null;
  new_last_four: string | null;
  changed_at: string;
  /** The bank the changed payee is at (#242). */
  connection_id?: string;
  bank?: string;
}

export interface PayeeChange {
  is_current_connection: boolean;
  current_is_current_connection: boolean;
  /** The bank this proposal is for (#242); null when that connection is gone. */
  bank?: { connection_id: string; account_name: string; provider: string; is_default: boolean } | null;
  proposal: Payee;
  vendor_name: string;
  current: Payee | null;
}

export interface WorkflowProposal {
  proposal: {
    id: string;
    vendor_id: string | null;
    workflow: Workflow;
    reason: string | null;
    proposed_by: string;
    created_at: string;
  };
  vendor_name: string | null;
  current: Workflow | null;
}

export interface BankNotice {
  kind: 'airwallex_check' | 'airwallex_unfunded';
  message: string;
  payment_id: string;
  group_id: string | null;
  bill_id: string;
  vendor_id: string;
  invoice_number: string;
  amount_cents: number;
  status: string;
  bank_status: string | null;
  since: string;
}

export interface LedgerNotice {
  kind: 'duplicate_invoice';
  bill_id: string;
  vendor_id: string;
  vendor_name: string;
  invoice_number: string;
  amount_cents: number;
  currency: string;
  provider: string;
  provider_name: string;
  error_code: string;
  message: string;
}

export interface DirectoryNotice {
  kind: 'last_admin_removal_blocked' | 'reconcile_guard_triggered' | 'seat_refused' | 'seat_pending';
  subject_key: string;
  person_id: string | null;
  details: Record<string, unknown>;
  message: string;
  first_seen_at: string;
  last_seen_at: string;
}

export interface Inbox {
  bills: BillItem[];
  payee_changes: PayeeChange[];
  workflow_proposals: WorkflowProposal[];
  rule_proposals?: {
    proposal_id: string;
    id: string;
    reason: string | null;
    proposed_by: string;
    proposed_at: string;
    rules: { name: string; description: string }[];
    groups?: {
      define: { name: string; description?: string | null }[];
      add: { group: string; vendor_ids: string[]; vendors: { id: string; name: string }[] }[];
    } | null;
  }[];
  pay_by_notices?: {
    bill_id: string;
    vendor_id: string;
    vendor_name: string;
    invoice_number: string;
    amount_cents: number;
    payable_cents: number;
    currency: string;
    pay_by: string;
    rule: string;
    overdue: boolean;
  }[];
  request_workflow_proposals: import('../requests/ProposalSummary').RequestProposalItem[];
  uncharged_bills?: {bill_id:string; vendor_name:string; invoice_number:string; last_four:string; funded_at:string}[];
  site_notices?: {site_id:string;vendor_id:string;name:string;period:import('../sites/period').SitePeriod}[];
  funding_withdrawn?: { bill_id: string; vendor_id: string; vendor_name: string; invoice_number: string; amount_cents: number; released_at: string | null; reason: string | null; unfunded_pos: { po_id: string; po_number: string }[] }[];
  /** Exported NACHA batches still unsettled more than 5 days past their effective date. */
  stale_nacha_batches?: import('../pages/NachaBatches').NachaBatchSummary[];
  /** Airwallex payments to look at in Airwallex: no clear answer for a day, or a wallet that can't fund one. */
  bank_notices?: BankNotice[];
  /** Ledger posting collisions (e.g. duplicate invoice number / DocNumber) needing a person's review. */
  ledger_notices?: LedgerNotice[];
  /** Organisation directory alerts for Admins (last-Admin removal blocked, reconciliation guard). */
  directory_notices?: DirectoryNotice[];
  /** Bank details from the vendor portal, held for a person to decide on. */
  portal_payment_details?: PortalPaymentDetails[];
  /** Vendors whose contacts changed where they are paid, not yet marked seen. */
  vendor_payee_changes?: VendorPayeeChange[];
  /** Requests on a step you review, or approved and waiting for you to complete. */
  requests?: import('../requests/model').RequestSummary[];
  /** Your own requests, sent back to you for changes. */
  requests_sent_back?: import('../requests/model').RequestSummary[];
  count: number;
}

export const METHOD: Record<string, string> = {
  ach: 'ACH',
  check: 'Check',
  domestic_wire: 'Wire',
  real_time_payment: 'Real-time payment',
  fednow: 'FedNow',
};
