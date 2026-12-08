export interface CreditDraft {
  credit_number: string | null;
  credit_date: string | null;
  amount_cents: number | null;
  names_invoice_number: string | null;
  pages: number[];
}

export interface Credit {
  id: string;
  vendor_id: string;
  document_id: string | null;
  credit_number: string;
  credit_date: string;
  amount_cents: number;
  applied_cents: number;
  remaining_cents: number;
  voided_at: string | null;
  void_reason: string | null;
  applications: { id: string; bill_id: string; amount_cents: number }[];
}

export interface BillCredits {
  credited_cents?: number;
  credits?: { credit_id: string; credit_number: string; amount_cents: number }[];
  vendor_unapplied_credit_cents?: number;
  suggested_credits?: { credit_id: string }[];
}
