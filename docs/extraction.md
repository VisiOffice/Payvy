# Reading bills from documents

Every document that lands in the inbox, by upload or by email, can be read by a model: vendor,
invoice number, dates, line items, tax and total. Payvy checks what the model says, matches it to a
vendor on file and keeps it as a draft. Nothing becomes a bill until someone calls `bill.create`
with it.

## What happens

1. **The model reads the page.** It fills in one fixed schema and copies amounts exactly as
   printed ("1,234.56"), with no arithmetic. The same schema goes to every provider. For each page
   it reads, it also reports `page_kinds` (`invoice`, `credit_memo`, `statement`, `remittance`,
   `terms`, `cover` or `other`), used by per-vendor page rules (`docs/document-pages.md`) and to
   keep non-invoice pages out of `invoices` groups. Any credit memos in the file are listed in the
   separate `credit_memos` array.
2. **Payvy checks it.** Amounts become cents, or the field fails if they can't be read exactly. The
   lines must add up to the total, with or without the tax. Subtotal plus tax must equal the total.
   The due date can't be before the invoice date. The document must be an invoice, not a statement,
   credit memo, receipt or quote, and in US dollars.
3. **Payvy matches the vendor.** An account number on file is the strongest match, then remembered
   vendor markers (high confidence) and the email domain (free mail like gmail.com doesn't count),
   then the name, ignoring case, punctuation and suffixes like LLC. If two vendors fit equally
   well, a person chooses. If the vendor already has a bill with this invoice number, the draft is
   flagged as a duplicate.
   When the printed name includes a branch or location, review can suggest an existing vendor
   before offering to add a new one. A bare prefix requires at least two words in the existing
   name after removing legal suffixes. A single word needs a branch separated by a spaced dash,
   comma or parentheses. A person chooses whether to use the suggestion.
   After a failed vendor check, choosing a vendor offers to remember an unclaimed printed
   account number when the reading identifies a single invoice at the current arrangement version
   and the bill takes every visible page. A picker selection starts checked. A name-only
   suggestion starts unchecked. Checking the box sends `remember_account: true` with the extraction ID.
   Payvy records the number from that reading and the bill in one transaction under the person's
   name. When the number is newly saved, the result and the bill event (`bill.created` or
   `bill.invoice_received` for a stacked copy) include the printed number as `account_remembered`.
   The app confirms the number and vendor. Later invoices can match on the account. If another
   vendor in the company has the number, review names it and the person can still enter the bill
   without remembering it.
   Agents can maintain accounts explicitly with `vendor.add_account`.

   **Vendor markers** let a person teach Payvy how a vendor's invoices identify it even when the
   invoice has no account number:
   - In invoice review, **Select from invoice** lets a person drag over text on the PDF's text
     layer (disabled with an explanation on scanned pages without word positions), pick or confirm
     the vendor, and save the quote with **Remember this for \<vendor\>** (checked by default) when
     creating the bill (`bill.create` with `remember_marker`), or directly through `vendor.marker_add`
     (person-only, Prepare).
   - When a person corrects the vendor on a reading whose printed `vendor_name` didn't match, the
     same checkbox offers to save that printed name (`source = printed_name`) with no selection.
   - Quotes are grounded against the document's page text (`source_text.rs` / `invoice_evidence`
     normalisation) and stored in `vendor_markers` with a unique live `(org_id, key)` index. Keys
     shorter than 4 non-space characters, pure digits/dates/amounts, common invoice labels
     ("invoice", "total", "service dates", "bill to", …), the company's own name, and keys already
     live for another vendor are refused.
   - During matching (`extraction::match_vendor`), a live marker key found as a whole phrase in the
     document's normalized page text — or equal to the read `vendor_name`'s normalized key — matches
     at **High** confidence (`printed '<quote>', remembered for <vendor>`). Markers never widen name
     matching to anything fuzzy. If markers for two different vendors appear, or a marker conflicts
     with an account-number match for a different vendor, Payvy reports no match with a reason
     naming both.
   - Adding a marker re-checks unmatched inbox documents using their stored page text and readings,
     with no new model call. Live markers show on the vendor page with **Retire**
     (`vendor.marker_retire`, person-only, reason required). Agents may list markers
     (`vendor.marker_list`) but never add or retire them.
4. **The result is kept** on the document (`document.get` → `extractions`). It has every check with
   its reason, `ready` (true when every check passed) and `bill_input`: the exact `bill.create`
   input it suggests. That input includes the lines when they can carry the total, with tax as its
   own line. If no vendor matched, `new_vendor` suggests one to create.
5. **Someone enters it.** A person or an agent calls `bill.create` with `bill_input`, as it is or
   corrected. The `bill.created` event records the extraction and which fields were corrected, so
   over time you can see how often each model is right. From there the bill follows its vendor's
   workflow like any other, so people still approve it.

With `PAYVY_EXTRACT_AUTO` on (the default), new inbox documents are read in the background by the
agent `extractor` within about 30 seconds. A failed read is recorded on the document with its error
and tried again after 15 minutes. After three failures, it waits for a person. Agents can also call
`document.extract` themselves; it refuses a document that was already read unless `again` is true.

## Carried balances

A bill's amount is what this invoice charges, never a balance carried from earlier invoices.

The model reads four separate printed amounts when present: `total` (this invoice's own charges,
tax included), `previous_balance` (carried from earlier invoices), `payments_received` (payments
and credits since the last invoice, sign included), and `amount_due` (the final balance the page
asks to be paid). Previous balances and payments are not line items.

Payvy drafts the bill from `total` and checks the printed arithmetic (`balance_adds_up`):
- `payments_received` always reduces `previous_balance` by its magnitude, whether printed with a
  sign (`-444.36`, `(444.36)`, `444.36-`) or as an unsigned positive figure (`444.36`).
- When both `previous_balance` and `amount_due` are printed,
  `previous_balance - |payments_received| + total` must equal `amount_due` to the cent.
- When `amount_due` is printed without a `previous_balance` and differs from `total`, the check
  fails.
- If a model puts the amount due in `total`, the line-items check fails rather than silently
  swapping fields.

When the net carried amount (`previous_balance - |payments_received|`) is positive, Payvy derives
an advisory notice on read (on both the draft and the created bill) comparing it against the
vendor's other open bills dated before this invoice. It names up to three open bills when the
totals match, or reports the difference when they do not. The notice blocks nothing.

## Credit memos

A credit memo reduces what is owed; it is never offered as a bill to pay.

- **Page kind and credit list.** `page_kinds` includes `credit_memo` (vendor page rules refuse it
  just like `invoice` and `other`). Parallel to `invoices`, the schema has a separate
  `credit_memos` array where the model lists every credit memo found in the file — whether
  standalone or bundled with a statement or invoices — with its `pages`, `credit_number`,
  `credit_date` (`YYYY-MM-DD`), `total` as printed, and `names_invoice_number` when printed.
  `extraction::invoices` never lets `credit_memo` pages enter an invoice group and drops any group
  made solely of credit memo pages. `extraction::credit_memos` validates credit memo page groups
  against the visible arrangement and keeps only pages classified as `credit_memo`. A standalone
  credit memo with no invoice groups can use its top-level fields when classifications are missing.
  The `credit_memo_pages` check identifies each credit page by its printed
  memo number and amount when available and asks the reader to record it as a
  credit. When invoice pages are present, it also says to keep the credit
  separate from the invoice. The invoice keeps its own total.
  The file stays in review until every listed memo matches a live credit from
  that file by normalized credit number. Recording the last outstanding memo
  files the document if its visible pages yield no invoice. Mixed files stay
  in the inbox for invoice entry.
- **Suggested credit (`CreditDraft`).** Built deterministically from a standalone `credit_memo`
  reading or from one accepted credit group (`credit_from_read`, `credit_from_group`,
  `credit_drafts`), with the vendor matched by the same rules as invoices, `credit_number`,
  `credit_date`, positive magnitude `amount_cents`, `names_invoice_number`, and `pages`. Credits
  printed as `-20.00`, `(20.00)`, `($20.00)`, `20.00-`, or `20.00 CR` (or an unsigned positive
  figure on a credit memo) become the positive magnitude in cents; invoices keep refusing negative
  totals as bill amounts.
- **Checks for a credit reading** (same `{ check, ok, detail }` shape as invoice checks):
  - `is_credit_memo`: the reading or group is a credit memo;
  - `total`: printed, readable, and non-zero (a zero total fails);
  - `credit_number`: present and non-empty after normalization;
  - `credit_date`: present and a valid `YYYY-MM-DD` date;
  - `vendor`: plain match to one vendor on file (same matching as invoices);
  - `lines_add_up`: included when lines are printed, verifying the lines (with or without tax)
    agree with the credit total magnitude.
- **Stored readings.** Statement-only readings keep failing `is_invoice` as before. When a file also
  holds credit memo pages (such as a statement with a credit memo page attached) or is a standalone
  credit memo, the stored `Draft` exposes the parsed credit drafts in its additive `credit_drafts`
  field (omitted when empty), leaving all existing fields unchanged so older stored readings still
  deserialize.

## Your own agent's reading

A company can read with its own agent and model instead, as on the hosted plan without Payvy's
reader. The agent:
1. downloads the file (`document.get` has a link);
2. fills in the same schema the models fill, as printed;
3. submits it with `document.submit_reading` (`document_id`, `reading`, and optionally `model`,
   the model it used).

Payvy then does steps 2 to 4 exactly as above:
- It runs the same checks, vendor matching, duplicate detection and multi-invoice split.
- It keeps the result as an extraction with provider `agent`, the model named and the agent as
  `created_by`. The review screen shows it like any other reading.
- `bill.create` with its `extraction_id` records the corrections in the same way.

Payvy makes no model call and records no AI usage for it, so no reader entitlement is needed. The
command's input schema embeds the reader's schema, and a registry test fails if the two drift
apart.

## Choosing a model

Set `PAYVY_EXTRACT_PROVIDER` and its key. Two backends cover nearly everything:

| Provider | Settings |
|---|---|
| Claude (default model `claude-sonnet-5-5`) | `PAYVY_EXTRACT_PROVIDER=anthropic`, `PAYVY_EXTRACT_API_KEY` |
| OpenAI | `openai-compatible`, key, `PAYVY_EXTRACT_MODEL` |
| Gemini | `openai-compatible`, `PAYVY_EXTRACT_BASE_URL=https://generativelanguage.googleapis.com/v1beta/openai`, key, model |
| Grok | `openai-compatible`, `PAYVY_EXTRACT_BASE_URL=https://api.x.ai/v1`, key, model |
| OpenRouter (most models) | `openai-compatible`, `PAYVY_EXTRACT_BASE_URL=https://openrouter.ai/api/v1`, key, model |
| A model on your own server | `openai-compatible`, `PAYVY_EXTRACT_BASE_URL=http://127.0.0.1:11434/v1` (Ollama) or your vLLM URL, model, no key |

A local model keeps every invoice on your own hardware. It has to accept images or PDFs. PDFs are
sent as a `file` part, which not every OpenAI-compatible server supports yet. TIFF scans aren't sent
to any provider; convert them to PDF.

Smaller models make more mistakes. The checks catch most of them, so you'll see more drafts that
aren't ready, not more wrong bills.

## Measuring a model

`fixtures/invoices` holds sample documents with known answers. They include an invoice with tax, one
without, one with a discount line, a statement, a statement bundled with a credit memo, and
standalone credit memos. Score the configured model against them:

```bash
PAYVY_EXTRACT_PROVIDER=anthropic PAYVY_EXTRACT_API_KEY=... cargo run -- extract-eval fixtures/invoices
```

This sends each document to the model, so it costs a few requests. It prints the fields it got right
and wrong for each document, and exits non-zero if any field is wrong. To add a case, add a
document and its expected answer to `fixtures/invoices/make.py` and run it.

## What isn't done yet

- Re-matching the vendor after you create one without reading the document again (for now,
  `again: true`, or enter the bill from the draft yourself).
- Multi-page statements split into their invoices, and currencies other than US dollars.
- Learning a vendor's layout from corrections. The corrections are recorded, so this can come later.

## Currency

The reader keeps the invoice's printed currency (ISO 4217). Amounts are converted to integer minor units with that currency's exponent — JPY totals stay whole yen, KWD keeps three decimals — and the suggested `bill_input` carries the currency into `bill.create`. An unknown code fails the `currency` check. See [bill-currencies.md](bill-currencies.md).
