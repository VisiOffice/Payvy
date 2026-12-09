# Document pages

A document's pages can be put in order, turned and hidden, and every change is on its history.
Two inbox documents can also be merged before entry. Supporting documents can be filed beside a
bill at any time through payment. Originals stay in storage and each bill pins its source arrangement.

## The model

- **The original never changes.** It stays in storage under its content hash, so duplicate
  detection and the evidence trail are as they were. `document.get`'s download link and the web
  viewer's file are always the original.
- **An arrangement is a list of the document's pages**, in the order to show them, each
  `{ "page": 3, "rotation": 90, "hidden": false }`. `page` is the page number in the original
  file for a single-file arrangement. Imported pages also carry a source, described below.
  Rotation is clockwise: 0, 90, 180 or 270. A fresh upload's pages are every page of the file; a
  document split from it, or one that had pages split off, has fewer (see Splitting).
- **Arrangements are versioned, never edited** (`document_arrangements`, migration 0016). Each
  change adds a row with the next version; the current version is the highest. A document with no
  row is at **version 0**: every page in order, upright. Existing documents need no backfill.
- **Page count.** `documents.page_count` is read from the file when it arrives: images are one
  page; a PDF is opened with `lopdf` off the async runtime and behind a panic guard, using the page
  tree's own count (what pdf.js shows) and falling back to walking the tree. A file that can't be
  read stores 0 and can't be arranged; nothing crashes. Documents from before the migration have
  no count, and are counted (and the count kept) the first time `document.get`,
  `document.arrange` or `bill.get` needs it. That is a cached fact about immutable bytes, not a
  change to the document, so it has no event.
- **A bill pins the arrangement** it was entered from (`bills.arrangement_id`; NULL is version 0),
  as it pins its workflow version.

## Word and Excel files

A `.docx` or `.xlsx` that arrives by upload, the vendor portal or email is converted to PDF
on the way in, and the PDF is filed as the document: pages, reading, checks and duplicates
work as for any PDF. The type is read from the bytes — a ZIP whose `[Content_Types].xml`
declares the wordprocessing or spreadsheet main part — never from the filename. A ZIP that
is neither, a macro-enabled file (`.docm`, `.xlsm`) and the old binary `.doc` and `.xls` are
refused, with a message that says to send a PDF.

The original is kept: stored under its own content hash and recorded on the document
(`original_kind`, `original_sha256`, `original_filename`, `original_size_bytes`, migration
0085). The same file sent twice is recognised by the original's hash before it is converted
again, so it stacks as a resend. Document review shows "Converted from Word" or "Converted
from Excel" with a download of the original, served by the document file route
(`/api/documents/{id}/file?original=1`) under the same authorization as the PDF. The PDF is
the record of what Payvy read; the original is the record of what was sent. Converted pages
can differ from what the vendor saw (fonts, page breaks), and a converted file often gains
a nearly empty trailing page, which the page tools above can hide. For a spreadsheet the
PDF is Payvy's rendering of it: every visible sheet in order, on the workbook's own saved
page setup (its paper, orientation, margins and scaling), so a long sheet runs over
several ordinary pages and the normal page limit applies; hidden sheets are not printed
by Calc and stay only in the original, as do comments and formulas.

Conversion is optional and isolated, and normally runs in the separate converter
service (see `docs/converter.md`): Payvy stores the original, signs a read link for it
and a write link for a temporary key under the company's prefix, and the service scans
and converts it and answers only a verdict. Payvy reads the PDF back, checks it like
any document and verifies its page count, size and SHA-256 against the verdict before
filing it under its own content hash, and deletes the temporary object on every path.
A self-hoster who prefers one box can instead name a local LibreOffice program
(`PAYVY_OFFICE_CONVERTER`); setting both backends is a start-up error, and with neither,
Word and Excel files are refused with the PDFs-and-images message. A hostile archive
(too many entries, too much declared uncompressed data, or a `vbaProject.bin` part
whatever its content types say) is refused from its bytes before anything runs.
Conversion runs headless in a fresh temp directory with a cleared environment and its
own profile carrying the strict security settings (macro security at the highest
level, no trusted locations, link updates never, untrusted-link blocking on), a
60-second limit that kills the whole process group, a 200-page limit, an output size
limit, and — in the service — network isolation for the LibreOffice child that is
required, not best-effort (the local backend decides its isolation once at start-up).
Conversions at once are bounded on both backends; a caller that finds no slot is
refused as busy, and when the service is down the file is refused with "try again in
a few minutes" and nothing is filed. Formulas are not recalculated and external
links are not refreshed, so the PDF shows the values the file was saved with. For
portal uploads a scan refusal from the service is recorded as the malware scan
refusing the file, and a conversion that fails, times out or is over a limit is
recorded as a not-accepted upload that counts against the vendor's daily limit.
Like every effect outside the database, conversion is skipped in preview, but a
preview with no converter configured is refused, so it never succeeds where the
commit must fail.

## Filing a credit memo

Recording a credit files its inbox document when the reading shows no invoice
on the visible pages and every entry in its `credit_drafts` matches a live
credit from that document by normalized credit number. An unmatched or
unnumbered draft keeps the file in review. Invoice pages that have been hidden or split off do not
keep a memo in review. A file with a visible invoice stays in the inbox so the
invoice can still become a bill. An unread file, a failed reading, or newly
visible pages the old reading cannot account for also stay in review.

`document.get` and `document.list` report the filing target in `credit_id`
and identify each memo entered from the file in `recorded_credits`, including
memos from mixed files and voided memos. Pages filed with a credit stay together.
Voiding the filing credit links the document to the earliest remaining live
credit from the same file. If none remain, it clears `credit_id` and returns
the file to the inbox. Voiding a different memo preserves the existing filing.
History records a filing or relink as `document.filed` and a return to the
inbox as `document.unfiled`.

Migration 0073 also files existing inbox documents in each company when a live
credit refers to the file and its latest reading attempt succeeded at the
current arrangement version. The reading must be a statement or credit memo
with no listed invoices, no visible page classified as an invoice, and a live
credit from the file for every listed memo (its number exactly as printed). The earliest live credit becomes
the filing target, with the credit ID breaking ties in recording time. The migration
writes no event rows.

## `document.arrange`

Routine tier, for people and agents alike. An agent's change is recorded under its name.

```json
{ "document_id": "…", "expected_version": 2,
  "pages": [{ "page": 3 }, { "page": 1, "rotation": 90 }, { "page": 2, "hidden": true }] }
```

- `expected_version` is `pages.version` from `document.get`. If someone changed the pages since,
  the command is refused (conflict) and names who made the newer version.
- `pages` must name every page of the document (its current arrangement) exactly once, and no
  other (no duplicates, none missing, none that moved to another document), with a quarter-turn
  rotation, and leave at least one page visible. The same arrangement as the current
  one is an error, as any write that changes nothing is.
- Refused for a document set aside as not a bill, and for a **locked** document (below).
- It writes the new version and a `document.arranged` event whose payload has `changes` and a
  `summary` in words. `changes` lists, with stable arrangement page numbers:
  `{change: "moved", page, to, of}` (one page moved to place `to` of `of`),
  `{change: "reordered", order}` (several moved at once), `{change: "rotated", page, from, to}`,
  `{change: "hidden", page}` and `{change: "restored", page}`. When two neighbours swap, the page
  that moved towards the front is the one named.
- If the document is filed with a bill that is still open and unapproved, the bill's pin moves to
  the new version and the bill gets a `bill.pages_arranged` event, so its own history says so.
- It returns the document as `document.get` does.

## The lock

Approvers approved what they saw. A filed document's pages lock once its bill has **any
approval**, or is no longer open (released, paid, voided or rejected). `document.get` reports
`pages.locked` and `pages.locked_reason`: "Pages are locked after approval" once the bill has an
approval or was released or paid; "Pages are locked: the bill is void" (or rejected) when it closed
without one. A trashed document is locked too.

Rearranging pages doesn't count as entering or uploading a bill for the separation-of-duties rule
(`duties.rs` is unchanged).

## Supporting documents

`bill.attach_document` files an inbox document beside a bill, with an optional note of up to 240
characters. People and agents use Prepare. Approval, release and payment allow filing, while void
and rejection close it. The file appears in Filed and in the bill’s Supporting documents section,
with its filename, page count, who added it, when and their note. The bill and document both record
the event. Only a person can return the file to the inbox with `bill.detach_document`. Its
`bill_supporting_documents` row keeps the removal actor and time.

Supporting pages remain arrangeable because the bill never pinned them. Split or undo a split
after detaching. The invoice’s arrangements, approval, readings, resend stack, payable amount
and duties depend only on the invoice sources. `document.get.supports_bill_id` identifies the
supported bill. Uploading from the section calls `document.upload` with `supporting: true` before
attaching. The automatic reader skips that upload, including between the two commands and after
detach. A person or agent can still request a reading explicitly once it is back in the inbox.
The same file hash cannot be attached twice at once, even via two split parts.

## Merging before entry

Select the first document and the file to append in the inbox, or call
`document.merge { document_id, expected_version, other_document_id, other_expected_version }`.
People and agents use Prepare. The two documents must be different, in the same company and in
the inbox. Both versions are checked under row locks. The first keeps its current pages and
appends all of the second’s arranged pages, including their rotation and hidden flags. The second
gets an empty arrangement and `status: "merged"` with `merged_into` pointing to the first.
Both histories record `document.merged` under the caller’s name.

**Page identity.** In `{ "page": 4, "source": { "document_id": "…", "page": 1 }, "rotation": 90,
"hidden": false }`, 4 is the stable page ID used in arrange, split, reader output and evidence.
The source identifies physical page 1 of the named document’s immutable file. An omitted
`source` means the same numbered page in this document’s file, including in historical
arrangements and version-zero bill pins. There is no backfill. A merge allocates numbers above
every number previously used on the receiving document, even across undo. Reordering carries
the source forward. Supplying a different source for an existing page is refused. A split part
inherits its page IDs and sources. Merging again preserves the underlying physical references.
The receiving document keeps the vendor rule that hid an imported page. A page a person chose
to restore stays visible when a rule would otherwise hide it again.

`document.get.pages.sources` lists filenames, types and individual original download links.
The top-level download link still returns the first document’s original bytes. The viewer and
thumbnail strip resolve each page against its own original and display it with the saved rotation.
The bill viewer resolves the pages of the pinned version. The reader sends each visible source
file once in a single model request with the ordered page mapping. Classifications and citations
use arrangement IDs. Local text/OCR evidence is taken from the mapped physical page. Under the
submitter rule, uploaders of imported invoice pages count alongside the first document’s uploader.
The actor who merely merged the files gains no uploader duty from that action. A reading from
before the merge is out of date. No combined PDF is created.

**Undo merge** on the first document calls `document.unmerge { document_id }`. The latest merge
is undone first. Its imported pages must all still be present and the first document must be in
the inbox. Return any split-off imported pages first. The first keeps its other pages as currently
arranged. If undo would leave them all hidden, their pre-merge visibility is restored. If all its
visible pages were split away, it returns to the usual split-source state. The second returns to the
inbox with its complete pre-merge arrangement. Both get new versions and events. Once filed,
set aside, or merged into another document, the receiver cannot undo the merge from that state.

## What reads return

`document.get` adds:

- `pages`: `count` (null when the file can't be read), `version`, `arrangement_id`,
  `arrangement` (the pages as shown; the original's at version 0), `locked`, `locked_reason`, and
  `versions` (every version, newest first, with who and when);
- `history`: the document's events, newest first;
- on each extraction, `out_of_date`: true when it was read under an older arrangement version than
  the current one (`extractions.arrangement_version`).

`bill.get` adds `arrangement`: the pinned version and its pages, and `bill.arrangement_id`.

## Reading (extraction)

A reading made before the latest arrangement is flagged out of date; it isn't read again on its
own, because each reading costs a model call. For a single-file document, the model receives the original file, but when the document is only some of its pages (split from it, or with pages
hidden or reordered) the prompt names them: "Read only pages 4, 5 of this file, in that order; the
other pages belong to other documents." On that single-file path rotation doesn't reach the model, and a model can ignore
the instruction, which is why the checks still decide (a part that reads as two invoices fails
`one_invoice`). "Read again" reads with the current pages.

## Page kinds and vendor page rules

Some vendors attach non-invoice pages (an account statement, a remittance slip, printed terms or a
cover sheet) to every invoice file. Instead of guessing which pages to hide globally, Payvy lets a
person teach it per vendor.

- **Page kinds.** Every reading classifies the pages it read in `page_kinds`: `invoice`,
  `credit_memo` (a page that reduces what is owed or credits a prior charge/invoice), `statement`
  (including continuation pages with totals or aging, even with a payment stub), `remittance` (only
  a payment slip belonging to no statement), `terms`, `cover`, or `other`. `extraction::page_kinds`
  accepts the list only when every page is visible and no page is listed twice; invalid
  lists are ignored and omitted pages have no kind. `extraction::invoices` strips `credit_memo` pages
  from invoice groups and drops any group composed solely of non-invoice pages so a statement or
  credit memo is never split off as a fake bill. `extraction::credit_memos` validates the parallel
  `credit_memos` list against the visible arrangement. Only pages classified as credit memos remain
  in a group. The `credit_memo_pages` check identifies these pages even if the reader omitted
  the group. It asks the reader to record each memo as a credit and mentions keeping it
  separate from the invoice only when the file has invoice pages.
- **Per-vendor rules (`vendor_page_rules`).** Person-only (`vendor.page_rule_add`,
  `vendor.page_rule_retire`, `Permission::Prepare`; agents can read rules on `vendor.get` and
  cannot add or retire them). Allowed kinds are `statement`, `remittance`, `terms` and `cover` —
  never `invoice`, `credit_memo` and never `other` (enforced at both the command and the database
  CHECK). Managed on `/vendors/:id?tab=rules`.
- **When a rule applies.** When a reading is recorded (`document.extract` or
  `document.submit_reading`), in the same transaction, `extraction::pages_to_hide_by_rules` hides
  matching visible pages as the agent `workflow` (`document.arranged`, `by_rule = true`) only when
  **all** of these hold:
  1. the reading is not stale and matched exactly one existing vendor (plain match),
  2. the vendor has active page rules,
  3. the document is in the inbox and not locked or trashed,
  4. candidate pages are visible pages whose kind matches an active rule, excluding any page a
     person previously restored on this document,
  5. hiding the candidates leaves at least one visible page of kind `invoice`, and
  6. none of the candidates is in a suggested invoice group (`extraction::invoices`).
  If any condition fails, nothing is hidden and no error is recorded.
- **Clean vs. non-clean readings.** If every check passed and (in v2) no evidence points at a
  just-hidden page, the reading is stamped with the new arrangement version (`reading_predates_hiding: true`)
  so no second model call is spent. Otherwise the pages are still hidden and the reading stays out
  of date; where the background reader is on, it re-reads the remaining visible pages once and stops.
- **Offering a rule.** After a person creates a bill having left pages out (by hiding them or by
  unticking them), if every left-out page has an allowed kind (resolved from the most recent reading
  of that document that included each page, so it survives Hide → Read again) and the vendor has no
  active rule for it yet, the app offers once to always hide that kind for the vendor. Rule-hidden
  pages show "Hidden by a vendor rule" with **Show** in the page strip, and restoring one stops
  later readings from re-hiding it.

## Splitting (step 2)

Bill.com shows a multi-page PDF as "Pending Pages" with a checkbox per page: you tick the pages
of one bill and Enter Bill, and the rest stay in the inbox. Payvy does the same, with a command
under it.

### Split documents share their originals

- **Nothing is copied.** A document split from another is a new `documents` row with the same
  `storage_key`, `sha256`, size, type, source, email and received time, and `derived_from`
  pointing at the document it came from (migration 0018). Lineage stays within one organization:
  the foreign key is `(org_id, derived_from)`.
- **Its pages are its own arrangement**, which lists its stable page IDs and carries forward imported source references. Its version 1 is written at the split (by whoever split it), so a split document
  never has a version 0; every other page of the file is outside it. `document.arrange` accepts only
  a reordering of those pages, the viewer and page strip load the shared originals and draw only
  them, and the reader is told to read only them.
- **Page IDs stay stable** in the source, the part, events and the reader’s answer. That is why rejoining on undo can put
  pages back where they were, and why a suggested boundary can be checked against any document's
  pages without translating.
- **`pages.count` stays the file's page count** (a fact about the bytes, as in step 1); the number
  of pages a document has is the length of its arrangement. The web app shows that.
- **We chose this over copying page ranges into new PDFs** because the original must never change
  and nothing derived is stored (spec rules 1 and 6), and because it needs no PDF writer until
  step 4. The trade-off: `document.get`'s `download_url` (and `/api/documents/{id}/file`, which the
  viewer reads) is the whole original file, other invoices included, until server-side assembly.
  Both are scoped to the organization, which can see the source anyway.
- **Moved pages go away from the source**, rather than being hidden: its next arrangement version
  drops them. When no visible page is left it becomes **`split`** (a new document status) and
  leaves To review; its last arrangement keeps any hidden pages, so an undo can bring it back.
- **Duplicates.** "This exact file is already here" is by hash among files that arrived
  (`derived_from IS NULL`, a partial unique index replaces `UNIQUE (org_id, sha256)`), so split
  documents can share the hash while the same file arriving again is still refused, naming the
  document it first arrived as (even once that one is `split`).
- **Who made it.** A split document's `created_by` is whoever split it (the spec's answer to the
  separation-of-duties question: splitting creates a new document, and its creator is who split
  it). The original keeps its uploader.

### `document.split`

Routine tier, for people and agents. An agent's split takes effect at once (Robert's decision:
it moves no money and can be undone) and is recorded under its name.

```json
{ "document_id": "…", "expected_version": 1, "groups": [[1, 2, 3], [7]] }
```

- Each group becomes one new document, with its pages in the order given and with the rotation
  and hidden flag they had. It is named for its pages: `waste.pdf` → `waste (pages 1–3).pdf`.
- Refused: for a trashed, `split` or locked document (the lock as for `document.arrange`); for a
  stale `expected_version`; for no groups, an empty group, a page in two groups (or twice in one),
  a page not in the current arrangement; and for a group of only hidden pages (the new document
  would have nothing to show). A document filed with a bill (open and unapproved, so not locked)
  must keep a visible page; its bill moves to the new version with `bill.pages_arranged`.
- Events: `document.split` on the source (`parts`, `version`, `summary` "split pages 5–6 into a new
  document" or "split pages 1–3 and page 7 into 2 new documents") and `document.split_from` on each
  new document ("split this from waste.pdf (pages 5–6)").
- It returns the source as `document.get` does, plus `documents`: the new ones.
- `document.get` shows `split_from` (`{id, filename}`) and `split_into` (each part's id, filename,
  status, bill and pages); `document.list` gives each row `split_from`, and takes `status: "split"`.

### Undo: `document.unsplit`

`{ "document_id": "<the split-off document>" }`, routine, people and agents. Its pages go back to
the document it came from, each before the first page there with a higher number (so an unarranged
file gets its original order back), as that document's next version; a `split` source comes back to
To review. The split-off document gets an empty version and becomes `split`. Refused once it is
filed with a bill or set aside (or was already given back), and when the source is locked (filed
and approved, or trashed). Events `document.unsplit` on both ("took back pages 5–6 from …", "gave
pages 5–6 back to …").

### A bill from some pages: `bill.create` with `pages`

`bill.create` takes `pages` (stable arrangement page IDs, in order) and `expected_version` with
`document_id`. When `pages` leaves out some of the visible pages, the same transaction splits them
into a new document (as `document.split`) and files that with the bill, which pins its arrangement
(version 1). A refused bill (a duplicate invoice number, a stale version, a page the document
doesn't have) rolls the split back with it: there is never a split left behind by a failed bill.
`pages` naming every visible page files the whole document, as without `pages`. The extraction may
be the source document's reading; corrections are recorded against it. `bill.created` records
`document_id` and `split_from`.

### The reader's suggested invoices

- The schema has `invoices`: when the file holds more than one invoice, one entry each with the
  `pages` of the file it is printed on, its `invoice_number` and `total` as printed; empty for one.
  Parallel to it, `credit_memos` lists any credit memos found in the file (even a single credit
  memo bundled with a statement) with `pages`, `credit_number`, `credit_date`, `total` as printed,
  and `names_invoice_number` when printed. Credit memo pages never enter `invoices`. The
  instructions add these rules; the other fields are filled from the first invoice, so a single
  invoice reads exactly as before. Answers without the fields (older ones, fakes) still parse.
- `extraction::invoices` (pure, tested) accepts a suggestion of two or more groups only when every
  group has pages, each page is one of the document's visible pages, and no page is in two groups;
  pages are put in the document's order. Accepted groups are stored on the reading
  (`extractions.invoices`) and shown as `invoices` on each reading. Two or more invoices, or a
  suggestion that doesn't check out, fail a `one_invoice` check: such a reading isn't ready to be
  one bill as it stands.
- **A person's reading only suggests.** Document review shows "This file has 2 invoices", lists each
  (number, pages, total) with Select, and pre-ticks the first; the person confirms with Create bill.
- **An agent's reading splits straight away**, the background reader's included: `document.extract`
  by an agent on a file that arrived splits it into one document per invoice, in the same
  transaction, under the agent's name. Pages in no group (a statement or remittance page) stay in
  the source; when none are left it is `split`. The result carries `split.to_read`; the background
  reader reads each new document straight after, in the same pass, and an agent calling the API
  reads them itself (or the reader picks them up within its 30-second pass). If the split is
  refused (say a group of hidden pages), the reading stands and `split.error` says why.
- **It can't loop**: only a document with no `derived_from` is split this way, so a part, whatever
  its reading says, is never split again; its suggestion is only shown to a person. The source's
  own reading is out of date after the split and isn't read again on its own.

### Web

- Document review: the page strip has a checkbox per visible page ("Include page 3 in bill"), with All and
  None and "2 of 4 selected". With some but not all pages ticked, the button reads "Create bill
  from 2 pages" and runs `bill.create` with `pages`; with all ticked it is Create bill, as before;
  with none it is disabled ("Tick the pages for this bill"). Hidden pages have no checkbox.
- "This file has N invoices" lists the reader's groups still on the document, pre-ticks the first
  and fills its number and total; Select picks another.
- A split document shows "Split from X" with a link to the rest and Undo; the source lists "Split
  into"; the page history includes splits and undos. The documents list shows "Split from X" with
  Undo on each part still in To review. It all works at phone width (ticks in the Original document
  tab, Create bill in Invoice details).

## Web

- **Document review** shows a strip of page thumbnails above the original, drawn from the source files. PDFs use pdf.js. Each page can move earlier or later, turn a quarter clockwise, or be hidden;
  hidden pages show greyed with Restore. Every control is a labelled button ("Move page 3
  earlier"), so it works from the keyboard, and focus stays on the control after the save. Pages
  can also be dragged on desktop. Each change saves straight away through `document.arrange`; if
  someone else changed the pages first, the error is shown and the pages reload.
- **Page history** in the invoice details lists the last five changes in words: "Robert moved page
  3 to first", "claude-ap hid page 2".
- **Out of date:** when the latest reading predates the arrangement, a note says "Read before the
  pages were rearranged" with Read again.
- **Locked:** the controls are disabled and the reason is shown.
- **The viewers** on document review and on the bill page show the arrangement: in order, turned,
  hidden pages left out, with the highlights of what was read turned with their page. The bill
  page shows the arrangement the bill pinned. All of it works at phone width, including inside the
  "Original document" tab.
- **One page at a time on document review.** The viewer shows one page of the arrangement, fitted
  to the panel ("Fit page"; Fit width and zoom are still there), with Previous and Next, "Page 3 of
  22" (announced as it changes), and the keys ← → or J K, shown beside the counter and on the
  buttons' tooltips. The keys are ignored while typing (any field but a tick box), in a menu, list
  or radio group, while a dialog is open, and with Ctrl, ⌘, Alt or Shift held. Focusing a form
  field turns to the page its value was read from. A swipe turns the page on a touch screen when it
  fits the width. The toolbar has the page's own "Include page N in bill" tick, so pages can be ticked while
  flipping through. A one-page document (a photo) has no page controls.
- **The thumbnails can be hidden** (Show/Hide thumbnails). Hidden, the strip is one row: the page
  count, "N of M selected", All and None. The choice is kept in the browser (`localStorage`
  `payvy.review.thumbnails`); until someone chooses, they show for two to six pages and are hidden
  otherwise. Clicking a thumbnail shows that page; the page shown is outlined.
- **The header is one row** over the invoice details (back link, title, file name, status), so on
  a desktop the original starts at the top of the window. The bill page keeps every page in a
  column.

## Click-to-copy

On document review, text on a PDF's page can be copied into the form, as on Bill.com. It is pointer
and touch sugar over the viewer (`CopyLayer` in `web/src/viewer/DocumentViewer.tsx`, the state in
`web/src/documents/clickToCopy.tsx`); the fields still take typing and an ordinary Ctrl/⌘+V.

- **Runs.** pdf.js's text items are split into words, placed by their share of the item's width,
  and joined into runs (`web/src/viewer/runs.ts`): words on one line with about a space between
  them. A run breaks at a wider gap (two spaces, a column) and after a label ending in a colon, so
  "Invoice #: 85273" gives "Invoice #:" and "85273". Glyphs placed one by one are joined back into
  words. Hovering a run highlights it with "Click to copy: …"; Shift-click copies only the word
  under the pointer. The boxes turn and scale with the page, so rotation, zoom, fit modes and
  paging need nothing extra; the highlights of what was read stay underneath.
- **Copy, then paste.** A click (a tap on a touch screen) copies the run: a chip says "Copied
  85273 · Click a field to paste", and the text goes to the system clipboard too where the browser
  allows (a refusal is ignored). Clicking or focusing a field then fills it and the copied text is
  used up; Esc or the chip's button lets it go.
- **Or the field first.** With nothing copied, the field focused last says "Click text on the
  document to fill", and the next text clicked fills it, once. Typing in it, or choosing a value
  in it, means it isn't waiting any more, and focus moving to another control in the form clears
  it; focus moving to the viewer's own controls (page, zoom) keeps it.
- **Each field reads the text its own way** (`parseAmount`, `parseDate` in `match.ts`): Amount
  takes "$8,034.89" as 8034.89 (anything else goes in as it is, and the field's check says what's
  wrong); the dates take "6/15/26", "06/15/2026", "June 15, 2026" and the like, month first; text
  that isn't a date leaves the date alone and stays copied for another field. Invoice number and
  memo take the text trimmed. The vendor list opens with the text in its search (the longest start
  of it some vendor name contains), and the person picks: a vendor is never chosen or created.
- **Read only.** When the form can't change (filed, set aside, no `bill.create`) a click still
  copies to the system clipboard and says so; nothing waits to be pasted.
- **Accessibility.** The boxes are hidden from assistive technology (the form's fields are the
  way in), and every copy and fill is announced in a polite live region.
- **Not yet:** photos and scanned PDFs have no text layer, so there is nothing to click (the
  viewer says copying needs a PDF with text); OCR would add one. The bill's lines aren't editable
  on document review, so there is no line amount to paste into.

## Later steps

An explicit Split button on document review could call `document.split` for statements.
A download limited to the arranged pages would require server-side file assembly.
