import { InvoiceSiteAction, type SiteOffer } from '../sites/SiteEditor';
import { LineReview, type ReviewDetail, type ReviewPayload, type ReviewRevision, type ReviewValidation, type SourceEvidence, type ReviewAnalysis } from '../documents/LineReview';
import { CHECK } from '../documents/checks';
import { Allowed, useCan } from '../permissions';
import { useCallback, useEffect, useMemo, useRef, useState, type ComponentProps, type ReactNode } from 'react';
import { useLocation, useNavigate, useParams } from 'react-router';
import { usePageTitle } from '../title';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Collapsible } from '@astryxdesign/core/Collapsible';
import { DocumentCredits } from '../credits/DocumentCredits';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { Selector } from '@astryxdesign/core/Selector';
import { Kbd } from '@astryxdesign/core/Kbd';
import { typing } from '../documents/InboxViews';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { DocumentLoading, readWithin } from '../documents/Loading';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { ApiError, run } from '../api/client';
import { ReasonDialog } from '../inbox/ReasonDialog';
import { cents, date, dollars, money } from '../money';
import { DocumentViewer } from '../viewer/DocumentViewer';
import { parseAmount, parseDate } from '../viewer/match';
import { validateMarkerQuote } from '../viewer/select';
import { FIELD_LABEL, searchFor, searchSelector, short, useClickToCopy, type ClickToCopy, type FillKey, type Filled } from '../documents/clickToCopy';
import { useFieldSelect } from '../documents/fieldSelect';
import {
  highlightsOf,
  type BillLine,
  type DocumentDetail,
  type ExtractionSummary,
  type SuggestedInvoice,
} from '../documents/types';
import { PageStrip } from '../documents/PageStrip';
import { buildPageRuleOffers, type PageRuleOfferItem } from '../documents/PageRuleOffer';
import { SplitView } from '../documents/SplitView';
import { BatchProgress } from '../documents/BatchProgress';
import { describePages, historyLine, PAGE_EVENTS } from '../documents/pages';
import { useSession } from '../session';
import { ReaderLocked, useReaderLocked } from '../documents/ReaderLocked';
import {
  CustomValuesEditor,
  draftsToPayload,
  type CustomFieldDef,
} from '../customFields/CustomFields';

interface Vendor {
  id: string;
  name: string;
  email: string | null;
}

interface Form {
  vendor_id: string;
  invoice_number: string;
  invoice_date: string;
  due_date: string;
  /** Dollars as typed, e.g. "1,234.56". */
  amount: string;
  memo: string;
}

function formOfReview(p: ReviewPayload): Form {
  return {vendor_id:p.vendor_id ?? '',invoice_number:p.invoice_number,invoice_date:p.invoice_date ?? '',due_date:p.due_date ?? '',amount:p.total,memo:p.memo};
}

const EMPTY: Form = { vendor_id: '', invoice_number: '', invoice_date: '', due_date: '', amount: '', memo: '' };



/** A check's detail for a person: the server also writes it for agents. */
function checkDetail(c: { check: string; detail: string }, newVendor: string | undefined): string {
  if (c.check === 'not_a_duplicate') return 'This vendor already has a bill with this invoice number. Create bill will stack this copy on it, as the notice beside Create bill explains.';
  if (c.check === 'vendor' && newVendor) return `${newVendor} isn't one of your vendors yet. Add it, or choose another.`;
  if (c.check === 'vendor') return c.detail.replace(/; pick one$/, ': choose one.');
  return c.detail;
}

type ISODate = NonNullable<ComponentProps<typeof DateInput>['value']>;
/** A form date for DateInput: YYYY-MM-DD, or nothing. */
const iso = (s: string): ISODate | undefined => (/^\d{4}-\d{2}-\d{2}$/.test(s) ? (s as ISODate) : undefined);

/** The form as the model suggested it: its bill input if it made one, else its draft. */
function suggested(x: ExtractionSummary | undefined): Form {
  if (!x) return EMPTY;
  const b = x.bill_input;
  if (b) {
    return {
      vendor_id: b.vendor_id,
      invoice_number: b.invoice_number,
      invoice_date: b.invoice_date,
      due_date: b.due_date ?? '',
      amount: dollars(b.amount_cents),
      memo: b.memo ?? '',
    };
  }
  const d = x.extraction.draft;
  const m = x.extraction.vendor_match;
  return {
    vendor_id: m?.result === 'matched' ? m.vendor_id : '',
    invoice_number: d?.invoice_number ?? '',
    invoice_date: d?.invoice_date ?? '',
    due_date: d?.due_date ?? '',
    amount: d?.total_cents ? dollars(d.total_cents) : '',
    memo: d?.po_number ? `PO ${d.po_number}` : '',
  };
}

/** The pages a person can tick: the visible ones, in the order shown. */
function visiblePages(d: DocumentDetail): number[] {
  return (d.pages.arrangement ?? []).filter((p) => !p.hidden).map((p) => p.page);
}

/**
 * The invoices the reader found that are still here: each group whose pages
 * are all still this document's. Two or more is a file to split.
 */
function invoicesHere(d: DocumentDetail): SuggestedInvoice[] {
  const visible = visiblePages(d);
  const found = d.extractions[0]?.invoices ?? [];
  return found.filter((g) => g.pages.length > 0 && g.pages.every((p) => visible.includes(p)));
}

/** Where the choice to show or hide the page thumbnails is kept, per browser. */
const THUMBNAILS_KEY = 'payvy.review.thumbnails';

/** The thumbnails shown or hidden as last chosen; null when never chosen. */
function thumbnailsChoice(): boolean | null {
  try {
    const v = window.localStorage.getItem(THUMBNAILS_KEY);
    return v === 'shown' ? true : v === 'hidden' ? false : null;
  } catch {
    return null;
  }
}

/** Downloads the kept Word or Excel original through the document file route. */
async function downloadOriginal(url: string, filename: string): Promise<void> {
  const res = await fetch(url, {
    credentials: 'same-origin',
    headers: { 'x-payvy-client': 'web' },
  });
  if (!res.ok) throw new Error(`Couldn't download the original (${res.status})`);
  const blob = await res.blob();
  const made = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = made;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  window.setTimeout(() => URL.revokeObjectURL(made), 1000);
}

function keepThumbnailsChoice(open: boolean) {
  try {
    window.localStorage.setItem(THUMBNAILS_KEY, open ? 'shown' : 'hidden');
  } catch {
    // Private windows and blocked storage: it just isn't remembered.
  }
}

/** Without a choice, thumbnails show for a few pages and stay out of the way for many. */
const FEW_PAGES = 6;

/** "Invoice 85273", or its place when no number was read. */

interface ListedBill {
  bill: { id: string; invoice_number: string; amount_cents: number; state: string };
}

/**
 * One inbox document beside what was read from it: correct anything that's
 * wrong, then make it a bill. Corrections are recorded against the reading.
 */
/**
 * The review of one document. On its own page it takes the id from the URL.
 * `embedded` is the inbox's side-by-side pane: J/K belong to the list there,
 * so pages turn with the arrows only, and making a bill or setting the file
 * aside calls `onDone` instead of leaving the inbox. I/P/L still switch a
 * file of several invoices.
 */
export function DocumentReview({ id: given, embedded = false, onDone }: { id?: string; embedded?: boolean; onDone?: (offers?: PageRuleOfferItem[]) => void } = {}) {
  const can = useCan();
  const params = useParams<{ id: string }>();
  const id = given ?? params.id;
  const navigate = useNavigate();
  const toast = useToast();
  // Payvy's own reading isn't on this plan: the read buttons give way to a line saying so.
  const readerLocked = useReaderLocked();
  const { me } = useSession();
  const [detail, setDetail] = useState<DocumentDetail | null>(null);
  usePageTitle(embedded ? undefined : (detail?.document.filename ?? 'Inbox'));
  const [vendors, setVendors] = useState<Vendor[]>([]);
  const [billCustomDefs, setBillCustomDefs] = useState<CustomFieldDef[]>([]);
  const [customDrafts, setCustomDrafts] = useState<Record<string, string>>({});
  const [error, setError] = useState<string | null>(null);
  const [form, setForm] = useState<Form>(EMPTY);
  const [reviewDetail, setReviewDetail] = useState<ReviewDetail | null>(null);
  const [reviewPayload, setReviewPayload] = useState<ReviewPayload | null>(null);
  const [declinedAccount, setDeclinedAccount] = useState<string | null>(null);
  const [declinedMarker, setDeclinedMarker] = useState<string | null>(null);
  const [hasViewerText, setHasViewerText] = useState<boolean | null>(null);
  const fieldSelect = useFieldSelect<'vendor'>();
  const [reviewBusy, setReviewBusy] = useState(false);
  const [reviewExtraction, setReviewExtraction] = useState<string | null>(null);
  const [focus, setFocus] = useState<string | null>(null);
  /** The live bill this copy would stack on, when the vendor already has one with this number. */
  const [existingBill, setExistingBill] = useState<{ id: string; amount_cents: number } | null>(null);
  const [trashing, setTrashing] = useState(false);
  const [mobileView, setMobileView] = useState('details');
  const [reading, setReading] = useState(false);
  /** Pages ticked for the bill: the original's page numbers. */
  const [selected, setSelected] = useState<Set<number>>(new Set());
  /** The page the viewer shows: the original's page number. */
  const [evidenceFocus, setEvidenceFocus] = useState<SourceEvidence | null>(null);
  const [current, setCurrent] = useState<number | null>(null);
  /** A file of several invoices: cards, a table, or its pages one at a time. */
  const [splitMode, setSplitMode] = useState<'invoices' | 'pages' | 'table'>('invoices');
  // I, P, and L only apply once the file is several invoices and the switch is on screen.
  const multi = useRef(false);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!multi.current || typing(e)) return;
      const k = e.key.toLowerCase();
      const mode = k === 'i' ? 'invoices' : k === 'l' ? 'table' : k === 'p' ? 'pages' : null;
      if (!mode) return;
      e.preventDefault();
      setSplitMode(mode);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);
  /** How many invoices the cards hold, after any pages moved. */
  const [splitCount, setSplitCount] = useState<number | null>(null);
  const [thumbnails, setThumbnails] = useState<boolean | null>(thumbnailsChoice);
  const request = useRef(0);
  // Say before Create bill is pressed what it will do with a copy: look up
  // the vendor's bills whenever the vendor or number changes. The server
  // makes the same comparison again when the bill is created.
  useEffect(() => {
    const number = form.invoice_number.trim();
    if (!form.vendor_id || !number) {
      setExistingBill(null);
      return;
    }
    let active = true;
    // The server compares numbers the way duplicate detection does, so this
    // finds the bill however old it is and however the number is written.
    const timer = setTimeout(() => {
      run<{ bills: ListedBill[] }>('bill.list', { vendor_id: form.vendor_id, invoice_number: number })
        .then((r) => {
          if (!active) return;
          const found = r.result.bills.find((b) => b.bill.state !== 'void');
          setExistingBill(found ? { id: found.bill.id, amount_cents: found.bill.amount_cents } : null);
        })
        .catch(() => {
          if (active) setExistingBill(null);
        });
    }, 250);
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [form.vendor_id, form.invoice_number]);

  const load = useCallback(async () => {
    if (!id) return;
    const current = ++request.current;
    setError(null);
    try {
      const [d, v, review, cf] = await readWithin(Promise.all([
        run<DocumentDetail>('document.get', { document_id: id }),
        run<{ vendors: Vendor[] }>('vendor.list', {}),
        run<ReviewDetail>('document.review_get', { document_id: id }),
        run<{ custom_fields: CustomFieldDef[] }>('custom_field.list', { applies_to: 'bill' }).catch(() => ({ result: { custom_fields: [] as CustomFieldDef[] } })),
      ]));
      if (current !== request.current) return;
      setDetail(d.result);
      setVendors(v.result.vendors);
      setBillCustomDefs(cf.result.custom_fields);
      setCustomDrafts({});
      // A file of several invoices starts with the first one ticked.
      const groups = invoicesHere(d.result);
      const first = groups.length > 1 ? groups[0] : undefined;
      const form = suggested(d.result.extractions[0]);
      setReviewDetail(review.result);
      setReviewPayload(review.result.review?.payload ?? review.result.initial);
      setReviewExtraction(review.result.review ? review.result.review.extraction_id : review.result.extraction_id);
      setForm(review.result.required && review.result.review ? formOfReview(review.result.review.payload) : first ? withInvoice(form, first) : form);
      const creditPages = d.result.extractions[0]?.page_kinds?.filter(p => p.kind === 'credit_memo').map(p => p.page) ?? [];
      setSelected(new Set(first ? first.pages : visiblePages(d.result).filter(p => !creditPages.includes(p))));
      setError(null);
    } catch (e) {
      if (current === request.current) setError(e instanceof Error ? e.message : String(e));
    }
  }, [id]);
  useEffect(() => {
    setDetail(null);
    setCurrent(null);
    setHasViewerText(null);
    setDeclinedMarker(null);
    fieldSelect.reset();
    void load();
    return () => { request.current++; };
  }, [load, fieldSelect.reset]);

  /** The document again, keeping what was typed in the form. */
  const refresh = useCallback(async () => {
    if (!id) return;
    try {
      const d = await run<DocumentDetail>('document.get', { document_id: id });
      setDetail(d.result);
      return d.result;
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }, [id, toast]);

  // Bills being made from this file on the server: follow along until done.
  const batchRunning = !!detail?.bill_batch && !detail.bill_batch.done;
  useEffect(() => {
    if (!batchRunning) return;
    const t = setInterval(() => void refresh(), 2000);
    return () => clearInterval(t);
  }, [batchRunning, refresh]);

  /** The pages as they are now, keeping the ticks on pages still shown. */
  const arranged = useCallback((d: DocumentDetail) => {
    setDetail(d);
    const visible = visiblePages(d);
    setSelected((s) => new Set([...s].filter((p) => visible.includes(p))));
  }, []);

  const showThumbnails = useCallback((open: boolean) => {
    setThumbnails(open);
    keepThumbnailsChoice(open);
  }, []);

  const latest = detail?.extractions[0];
  const vendorSelection = fieldSelect.selections.vendor ?? null;
  const highlights = useMemo(() => {
    const answer = detail?.extractions.find(x => x.extraction.id === reviewExtraction)?.extraction.answer;
    const sourceLines = answer?.lines ?? [];
    return [
      ...(vendorSelection ? [{ key: 'selected-vendor', label: 'Selected for vendor', candidates: [vendorSelection.quote], page: vendorSelection.page }] : []),
      ...(evidenceFocus?.quote ? [{key:'evidence',label:'Cited source text',candidates:[evidenceFocus.quote],page:evidenceFocus.page ?? undefined}] : []),
      ...highlightsOf(latest?.extraction.answer),
      ...sourceLines.map((row,i) => ({key:`line-${i}`,label:`Original line ${i+1}`,candidates:[row.description].filter(Boolean)})),
    ];
  }, [latest, detail, reviewExtraction, evidenceFocus, vendorSelection]);

  const activeReview = !!reviewDetail?.required;
  const currentReview: ReviewPayload | null = reviewPayload ? { ...reviewPayload,
    vendor_id: form.vendor_id || null, invoice_number: form.invoice_number,
    invoice_date: form.invoice_date || null, due_date: form.due_date || null,
    total: form.amount, memo: form.memo,
  } : null;
  const reviewDirty = JSON.stringify(currentReview) !== JSON.stringify(reviewDetail?.review?.payload)
    || reviewExtraction !== reviewDetail?.review?.extraction_id;
  const reviewReady = !!reviewDetail?.review && !reviewDirty
    && reviewDetail.review.arrangement_version === detail?.pages.version
    && (reviewDetail.validation.ready || (!!reviewDetail.review.summary_reason && reviewDetail.validation.header_ready));

  // Click-to-copy: text from the page into a field, read as that field reads it.
  const editable = !!detail && detail.document.status === 'inbox' && can('bill.create');
  const fill = (key: FillKey, text: string, field: HTMLElement | null): Filled => {
    const t = text.trim();
    const label = FIELD_LABEL[key];
    const filled = { ok: true, message: `Filled ${label} with ${short(t)}` };
    switch (key) {
      case 'invoice_number':
        setForm((f) => ({ ...f, invoice_number: t }));
        return filled;
      case 'po_number':
        setForm((f) => ({ ...f, memo: t }));
        return filled;
      case 'total': {
        // "$8,034.89" is 8034.89; anything else goes in as it is, and the field says what's wrong.
        const amount = parseAmount(t) ?? t;
        setForm((f) => ({ ...f, amount }));
        return { ok: true, message: `Filled ${label} with ${short(amount)}` };
      }
      case 'invoice_date':
      case 'due_date': {
        const d = parseDate(t);
        if (!d) return { ok: false, message: `“${short(t)}” isn't a date` };
        setForm((f) => ({ ...f, [key]: d }));
        return { ok: true, message: `Filled ${label} with ${date(d)}` };
      }
      case 'vendor_name': {
        // Never chosen or created for them: the vendor list opens, searched for it.
        if (field) void searchSelector(field, searchFor(t, vendors.map((v) => v.name)));
        return { ok: true, message: `Searching vendors for ${short(t)}: choose one` };
      }
    }
  };
  const copying = useClickToCopy(editable, fill);
  const setCopyHasText = copying.onHasText;
  const handleHasText = useCallback((has: boolean) => {
    setHasViewerText(has);
    setCopyHasText(has);
  }, [setCopyHasText]);

  // Straight from an upload: the document shows at once and its first
  // reading starts here, so nobody waits on a blank screen for the model.
  // The request is taken off the history entry first, so coming back to
  // this page or reloading it never reads a second time.
  const arrivedToRead = (useLocation().state as { readOnArrival?: boolean } | null)?.readOnArrival === true;
  const firstReadFor = useRef<string | null>(null);
  const docId = detail?.document.id;
  const unread = !!detail && detail.extractions.length === 0 && detail.document.status === 'inbox';
  useEffect(() => {
    if (!arrivedToRead || !docId || docId !== id || firstReadFor.current === docId) return;
    firstReadFor.current = docId;
    navigate('.', { replace: true, state: null });
    if (!unread || readerLocked) return;
    setReading(true);
    run('document.extract', { document_id: docId })
      .catch((e) => toast({ body: e instanceof Error ? e.message : String(e), type: 'error' }))
      .then(() => load())
      .finally(() => setReading(false));
  }, [arrivedToRead, docId, id, unread, readerLocked, navigate, load, toast]);

  if (error) return <div className="payvy-review-error"><Link href="/inbox">← Inbox</Link><h1>Review document</h1><Banner status="error" title="Couldn't load this document" description={error} /><Button label="Try again" variant="secondary" onClick={() => void load()} /></div>;
  if (!detail) return <DocumentLoading />;

  const doc = detail.document;
  const x = latest?.extraction;
  const billReading = activeReview ? detail.extractions.find(r => r.extraction.id === reviewExtraction) : latest;
  const printedAccount = billReading?.extraction.draft?.account_number;
  const owners = billReading?.account_owners;
  const otherOwners = owners?.filter(v => v.id !== form.vendor_id) ?? [];
  const visible = visiblePages(detail);
  const invoiceReading = x?.answer?.kind === 'invoice';
  const hasInvoicePages = visible.length === 0 ? invoiceReading : visible.some(page => {
    const classification = latest?.page_kinds?.find(p => p.page === page);
    return classification ? classification.kind === 'invoice'
      : invoiceReading || !!x?.answer?.invoices?.some(group => group.pages.includes(page));
  });
  const standaloneCredit = x?.draft?.kind === 'credit_memo' && !hasInvoicePages;
  const creditDrafts = x?.draft?.credit_drafts?.length ? x.draft.credit_drafts : standaloneCredit ? [{
    credit_number: x.draft?.invoice_number ?? null, credit_date: x.draft?.invoice_date ?? null,
    amount_cents: x.draft?.total_cents == null ? null : Math.abs(x.draft.total_cents),
    names_invoice_number: null, pages: [],
  }] : [];
  const creditOnly = standaloneCredit || (creditDrafts.length > 0 && !hasInvoicePages);
  const receiptOnly = !creditOnly && !hasInvoicePages && (x?.draft?.kind === 'receipt' || x?.answer?.kind === 'receipt');
  const receiptChargeId = detail.receipt_for_charge_id ?? doc.receipt_charge_id ?? null;
  const creditInFooter = creditOnly && doc.status === 'inbox' && can('bill.create');
  const creditSection = (doc.recorded_credits.length > 0 || creditDrafts.length > 0 || detail.extractions.some(e => e.extraction.draft?.credit_drafts?.length)) && (
    <DocumentCredits key={x?.id} documentId={doc.id} drafts={creditDrafts} vendors={vendors}
      recorded={doc.recorded_credits} onRecorded={async () => {
        const updated = await refresh();
        if (embedded && updated?.document.status === 'filed') onDone?.();
      }}
      vendorId={x?.vendor_match?.result === 'matched' ? x.vendor_match.vendor_id : undefined} />
  );
  const amountCents = cents(form.amount);
  const picked = visible.filter((p) => selected.has(p));
  // Some pages, not all: they become their own document, filed with the bill.
  const partial = visible.length > 1 && picked.length > 0 && picked.length < visible.length;
  const groups = doc.status === 'inbox' ? invoicesHere(detail) : [];
  const wholeInvoice = !partial && groups.length <= 1 && !billReading?.out_of_date
    && billReading?.extraction.draft?.kind === 'invoice' && billReading.invoices.length <= 1
    && !billReading.failed_checks.includes('one_invoice');
  const accountVendor = wholeInvoice && printedAccount && owners?.length === 0 && billReading?.failed_checks.includes('vendor')
    ? vendors.find(v => v.id === form.vendor_id) : undefined;
  const accountChoice = `${billReading?.extraction.id}/${form.vendor_id}`;
  const rememberAccount = !!accountVendor && declinedAccount !== accountChoice;
  const chosenVendor = vendors.find((v) => v.id === form.vendor_id);
  const selectedQuoteError = vendorSelection
    ? validateMarkerQuote(vendorSelection.quote, me.organization.name)
    : null;
  const printedMarker = billReading?.extraction.vendor_match?.result !== 'matched'
    ? billReading?.printed_name_marker
    : undefined;
  const printedMarkerConflict =
    !vendorSelection &&
    !!form.vendor_id &&
    !!printedMarker?.owner &&
    printedMarker.owner.id !== form.vendor_id
      ? printedMarker
      : null;
  const candidateMarker: { quote: string; page?: number; source: 'person_selected' | 'printed_name' } | null =
    can('vendor.marker_add') && chosenVendor
      ? vendorSelection && !selectedQuoteError
        ? { quote: vendorSelection.quote, page: vendorSelection.page, source: 'person_selected' }
        : !vendorSelection && printedMarker?.valid && !printedMarker.owner
          ? { quote: printedMarker.quote, source: 'printed_name' }
          : null
      : null;
  const markerChoice = candidateMarker
    ? `${doc.id}/${form.vendor_id}/${candidateMarker.source}/${candidateMarker.quote}`
    : null;
  const rememberMarker = !!candidateMarker && declinedMarker !== markerChoice;
  multi.current = groups.length > 1;
  // The suggested lines only add up while the amount is the one they were read with.
  const lines: BillLine[] | undefined =
    latest?.bill_input?.lines && amountCents === latest.bill_input.amount_cents ? latest.bill_input.lines : undefined;
  const missingCustom = billCustomDefs
    .filter((d) => !d.retired_at && d.required?.bill && !(customDrafts[d.key] ?? '').trim())
    .map((d) => d.label);
  const canCreate =
    !creditOnly && !receiptOnly && can('bill.create') &&
    doc.status === 'inbox' &&
    !!form.vendor_id &&
    !!form.invoice_number.trim() &&
    !!form.invoice_date &&
    !!amountCents &&
    missingCustom.length === 0 &&
    (visible.length <= 1 || picked.length > 0) && (!activeReview || (reviewReady && !partial && groups.length <= 1));
  const createLabel = partial ? `Create bill from ${picked.length} ${picked.length === 1 ? 'page' : 'pages'}` : 'Create bill';
  const set = (patch: Partial<Form>) => setForm((f) => ({ ...f, ...patch }));
  const picking = !creditOnly && !receiptOnly && doc.status === 'inbox' && !detail.pages.locked;
  const invoiceCount = splitCount ?? groups.length;
  // In the invoice cards, "Create N bills" is the one way to make them all;
  // one invoice is reviewed from its card.
  const cards = groups.length > 1 && splitMode !== 'pages';
  const totalPages = detail.pages.arrangement?.length ?? 0;
  const hasRuleHidden = (detail.pages.rule_hidden?.length ?? 0) > 0;
  const thumbnailsOpen = thumbnails ?? ((visible.length > 1 || hasRuleHidden) && totalPages <= FEW_PAGES);
  function tick(page: number, on: boolean) {
    setSelected((s) => {
      const next = new Set(s);
      if (on) next.add(page);
      else next.delete(page);
      return next;
    });
  }

  async function readAgain() {
    if (readerLocked) return;
    setReading(true);
    try {
      const firstRead = activeReview && !reviewDetail?.review && !reviewExtraction
        && JSON.stringify(currentReview) === JSON.stringify(reviewDetail?.initial);
      if (activeReview && reviewDirty && !firstRead) await saveReview();
      await run('document.extract', { document_id: doc.id, again: true });
      if (activeReview && !firstRead) {
        await refresh();
        const r = await run<ReviewDetail>('document.review_get', { document_id: doc.id });
        setReviewDetail(r.result);
      } else await load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally { setReading(false); }
  }

  async function saveReview() {
    if (!currentReview || !reviewDetail) return;
    setReviewBusy(true);
    try {
      const r = await run<{review: ReviewRevision; validation: ReviewValidation; analysis: ReviewAnalysis | null}>('document.review_save', {
        document_id: doc.id, extraction_id: reviewExtraction,
        expected_version: reviewDetail.review?.version ?? 0,
        arrangement_version: detail!.pages.version, request_id: crypto.randomUUID(), payload: currentReview,
      });
      setReviewDetail(d => d ? {...d, ...r.result, history:[r.result.review,...d.history]} : d);
      setReviewPayload(r.result.review.payload);
      toast({body:'Review saved'});
    } finally { setReviewBusy(false); }
  }
  async function acceptSummary(reason: string) {
    if (!reviewDetail?.review) return;
    setReviewBusy(true);
    try {
      const r = await run<{review: ReviewRevision; validation: ReviewValidation; analysis: ReviewAnalysis | null}>('document.review_accept_summary', {
        document_id:doc.id, expected_version:reviewDetail.review.version,
        arrangement_version:detail!.pages.version, request_id:crypto.randomUUID(),reason,
      });
      setReviewDetail(d => d ? {...d,...r.result,history:[r.result.review,...d.history]} : d);
      toast({body:'Summary-only decision recorded'});
    } finally { setReviewBusy(false); }
  }
  function useNewReading() {
    if (!reviewDetail) return;
    setReviewPayload(reviewDetail.initial); setForm(formOfReview(reviewDetail.initial));
    setReviewExtraction(reviewDetail.extraction_id);
  }

  async function splitForReview() {
    if (!partial || !can('document.split')) return;
    if (reviewDirty) await saveReview();
    const r = await run<{documents:{id:string}[]}>('document.split', {document_id:doc.id, expected_version:detail!.pages.version, groups:[picked]});
    const child = r.result.documents[0];
    if (child) { if (onDone) onDone(); else navigate(`/inbox/${child.id}`); }
  }

  async function addVendor() {
    const nv = billReading?.new_vendor;
    if (!nv) return;
    try {
      const r = await run<Vendor>('vendor.create', { name: nv.name, ...(nv.email ? { email: nv.email } : {}) });
      setVendors((vs) => [...vs, r.result].sort((a, b) => a.name.localeCompare(b.name)));
      set({ vendor_id: r.result.id });
      toast({ body: `Added ${r.result.name}` });
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function create(allowDuplicate = false) {
    if (!canCreate || !amountCents) return;
    try {
      const customPayload = draftsToPayload(billCustomDefs, customDrafts, false);
      const input = {
        vendor_id: form.vendor_id,
        invoice_number: form.invoice_number.trim(),
        invoice_date: form.invoice_date,
        amount_cents: amountCents,
        document_id: doc.id,
        ...(form.due_date ? { due_date: form.due_date } : {}),
        ...(form.memo.trim() ? { memo: form.memo.trim() } : {}),
        ...(Object.keys(customPayload).length > 0 ? { custom: customPayload } : {}),
        ...(activeReview ? { review_id: reviewDetail!.review!.id } : lines ? { lines } : {}),
        ...(billReading?.extraction.status === 'read' ? { extraction_id: billReading.extraction.id } : {}),
        ...(allowDuplicate ? { allow_duplicate: true } : {}),
        ...(partial ? { pages: picked, expected_version: detail!.pages.version } : {}),
      };
      type Created = {
        bill: { id: string };
        account_remembered?: string;
        marker_remembered?: { quote: string };
        rematched_documents?: string[];
        arrival?: { kind: string; received_count: number };
      };
      let accountUnsupported = false;
      const r = await run<Created>('bill.create', {
        ...input,
        ...(rememberAccount ? { remember_account: true } : {}),
        ...(rememberMarker && candidateMarker ? { remember_marker: candidateMarker } : {}),
      }).catch((err: unknown) => {
        if (!rememberAccount || !(err instanceof ApiError) || err.code !== 'invalid_input'
          || !/unknown field [`'"]remember_account[`'"]/.test(err.message)) throw err;
        accountUnsupported = true;
        return run<Created>('bill.create', {
          ...input,
          ...(rememberMarker && candidateMarker ? { remember_marker: candidateMarker } : {}),
        });
      });
      if (r.result.arrival) {
        toast({
          body:
            r.result.arrival.kind === 'revision'
              ? `Stacked on the existing bill as a revision (received ${r.result.arrival.received_count} times). It can't be paid until a person accepts or rejects it.`
              : `Stacked on the existing bill (received ${r.result.arrival.received_count} times). It won't be paid twice.`,
        });
      } else {
        toast({ body: partial ? 'Bill created. The other pages stay in To review.' : 'Bill created' });
      }
      if (r.result.account_remembered && accountVendor) {
        toast({ body: `Account ${r.result.account_remembered} saved for ${accountVendor.name}` });
      }
      if (r.result.marker_remembered && chosenVendor) {
        const rematched = r.result.rematched_documents?.length ?? 0;
        toast({
          body: rematched > 0
            ? `Remembered “${r.result.marker_remembered.quote}” for ${chosenVendor.name} and matched ${rematched} waiting ${rematched === 1 ? 'document' : 'documents'}`
            : `Remembered “${r.result.marker_remembered.quote}” for ${chosenVendor.name}`,
        });
      }
      if (accountUnsupported) toast({ body: 'The account was not remembered. This server does not support remembering accounts during bill creation.' });
      let offers: PageRuleOfferItem[] = [];
      if (can('vendor.page_rule_add') && detail) {
        const ruleHiddenSet = new Set((detail.pages.rule_hidden ?? []).map((h) => h.page));
        const personHidden = (detail.pages.arrangement ?? [])
          .filter((p) => p.hidden && !ruleHiddenSet.has(p.page))
          .map((p) => p.page);
        const unticked = partial ? visible.filter((p) => !selected.has(p)) : [];
        if (personHidden.length > 0 || unticked.length > 0) {
          try {
            const vr = await run<{ vendor: { name: string }; page_rules?: { page_kind: string }[] }>('vendor.get', {
              vendor_id: form.vendor_id,
            });
            const vendorName =
              vr.result.vendor.name ||
              vendors.find((v) => v.id === form.vendor_id)?.name ||
              'this vendor';
            offers = buildPageRuleOffers({
              vendorId: form.vendor_id,
              vendorName,
              hiddenPages: personHidden,
              untickedPages: unticked,
              pageKinds: detail.pages.page_kinds ?? [],
              existingRuleKinds: (vr.result.page_rules ?? []).map((pr) => pr.page_kind),
            });
          } catch {
            // Never block or fail bill creation if checking rules fails.
          }
        }
      }
      if (onDone) onDone(offers.length ? offers : undefined);
      else navigate(`/bills/${r.result.bill.id}`, offers.length ? { state: { pageRuleOffers: offers } } : undefined);
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function undoSplit() {
    const from = detail?.split_from;
    if (!from) return;
    try {
      await run('document.unsplit', { document_id: doc.id });
      toast({ body: `Pages put back in ${from.filename ?? 'the document they came from'}` });
      if (onDone) onDone(); else navigate(`/inbox/${from.id}`);
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  const checks = (x?.checks ?? []).filter(c => !activeReview || !['lines_readable', 'lines_add_up', 'subtotal_plus_tax', 'page_coverage_incomplete'].includes(c.check));
  // A vendor problem is settled once someone chooses or adds the vendor;
  // several invoices have their own notice below.
  const open = checks.filter(
    (c) => !c.ok && !(c.check === 'vendor' && form.vendor_id) && !(c.check === 'one_invoice' && groups.length > 1),
  );
  const passed = checks.filter((c) => c.ok);
  const balanceCheck = checks.find((c) => c.check === 'balance_adds_up');
  const hasBalanceAmounts =
    x?.draft?.previous_balance_cents != null ||
    x?.draft?.payments_received_cents != null ||
    (x?.draft?.amount_due_cents != null && x?.draft?.amount_due_cents !== x?.draft?.total_cents);
  const missing = [
    !form.vendor_id && 'choose a vendor',
    !form.invoice_number.trim() && 'enter the invoice number',
    !form.invoice_date && 'enter the invoice date',
    !amountCents && 'enter the amount',
    ...missingCustom.map((label) => `enter ${label}`),
  ].filter((m): m is string => !!m);

  const nameOf = (actor: string) => (actor === me.person.actor ? me.person.name : actor);
  const pageHistory = detail.history.filter((h) => PAGE_EVENTS.includes(h.kind)).slice(0, 5);
  const parts = detail.split_into.filter((p) => p.pages.length > 0);

  const match = x?.vendor_match;
  const vendorNote =
    match?.result === 'matched'
      ? `Matched ${match.name}: ${match.reasons.join('; ')}`
      : match?.result === 'ambiguous'
        ? `More than one vendor fits: ${match.vendor_ids
            .map((v) => vendors.find((x) => x.id === v)?.name ?? v)
            .join(', ')}. Choose one.`
        : undefined;

  return (
    <div className="payvy-document-review" data-mobile-view={mobileView} data-embedded={embedded || undefined}>
      <header className="payvy-review-header">
        {embedded ? <Link href={`/inbox/${doc.id}`}>Open full page</Link> : <Link href="/inbox">← Inbox</Link>}
        <h1>{creditOnly ? 'Review credit memo' : receiptOnly ? 'Review receipt' : 'Review invoice'}</h1>
        <p className="payvy-review-filename" title={doc.filename}>{doc.filename}</p>
        {receiptOnly && doc.status === 'inbox' && <Badge label="Receipt" variant="info" />}
        <span className="payvy-document-status">
          {doc.status === 'filed'
            ? 'Filed'
            : doc.status === 'merged' ? 'Merged'
            : doc.status === 'supporting' ? 'Supporting document'
            : doc.status === 'trashed'
              ? 'Not a bill'
              : doc.status === 'split'
                ? 'Split'
                : 'To review'}
        </span>
      </header>
      <div className="payvy-review-tabs"><SegmentedControl label="Document view" value={mobileView} onChange={setMobileView}>
        <SegmentedControlItem value="details" label={creditOnly ? 'Credit details' : receiptOnly ? 'Receipt details' : 'Invoice details'} /><SegmentedControlItem value="original" label="Original document" />
      </SegmentedControl></div>
      <div className="payvy-review-workspace">
      <section className="payvy-review-side" aria-label={creditOnly ? 'Credit details' : receiptOnly ? 'Receipt details' : 'Invoice details'} onFocusCapture={copying.onFormFocus}>
        <div className="payvy-review-body"><VStack gap={5}>
          <div className="payvy-invoice-summary">
            <span className="payvy-eyebrow">{creditOnly ? 'Credit details' : receiptOnly ? 'Receipt' : 'Invoice details'}</span>
            <Heading level={2}>{x?.draft?.vendor_name ?? (creditOnly ? 'Credit memo' : receiptOnly ? 'Card receipt' : 'Your invoice')}</Heading>
            {!creditOnly && amountCents !== null && amountCents > 0 && <strong className="payvy-invoice-amount">{money(amountCents)}</strong>}
            <p>{creditOnly ? 'Check the credit against the original memo.' : receiptOnly ? 'File this receipt on the card charge it proves.' : 'Compare these details with the original before creating a bill.'}</p>
          </div>

          {doc.merged_into && <Banner status="info" title="Pages merged into another document" description={<Link href={`/inbox/${doc.merged_into}`}>Open merged document</Link>} />}
          {detail.can_unmerge && can('document.unmerge') && <Button label="Undo merge" variant="secondary" onClick={async () => {
            try {
              const r = await run<DocumentDetail>('document.unmerge', { document_id: doc.id });
              arranged(r.result);
            } catch (e) { toast({ body: e instanceof Error ? e.message : String(e), type: 'error' }); void refresh(); }
          }} />}
          {Object.entries(detail.pages.sources ?? {}).map(([id, source]) => <Link key={id} href={source.download_url}>Download original {source.filename}</Link>)}
          {doc.converted_from && doc.original_download_url && (
            <Banner
              status="info"
              title={`Converted from ${doc.converted_from}`}
              description="This PDF is what Payvy read. The original file is kept as the vendor sent it."
              endContent={
                <Button
                  label={`Download original ${doc.original_filename ?? ''}`.trim()}
                  size="sm"
                  variant="secondary"
                  onClick={() => {
                    void downloadOriginal(doc.original_download_url!, doc.original_filename ?? 'original').catch((e) =>
                      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' }),
                    );
                  }}
                />
              }
            />
          )}
          {detail.supports_bill_id && <Banner status="info" title="Supporting document" description={<Link href={`/bills/${detail.supports_bill_id}`}>Open the bill this supports</Link>} />}
          {doc.status === 'filed' && doc.bill_id && (
            <Banner
              status="success"
              title="This document is a bill"
              description={<Link href={`/bills/${doc.bill_id}`}>Open the bill</Link>}
            />
          )}
          {doc.status === 'filed' && doc.bill_id && can('site.create') && (
            <FiledInvoiceSite key={doc.bill_id} billId={doc.bill_id} />
          )}
          {doc.status === 'filed' && receiptChargeId && (
            <Banner
              status="success"
              title="Filed as card receipt"
              description="This receipt is attached to a card charge and shows on every bill that charge paid."
              endContent={
                <Allowed command="card.detach_receipt">
                  <Button
                    label="Detach receipt"
                    size="sm"
                    variant="secondary"
                    clickAction={async () => {
                      try {
                        await run('card.detach_receipt', { charge_id: receiptChargeId, document_id: doc.id });
                        toast({ body: 'Receipt returned to the inbox' });
                        await load();
                      } catch (e) {
                        toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
                      }
                    }}
                  />
                </Allowed>
              }
            />
          )}
          {doc.status === 'trashed' && (
            <Banner status="info" title="Set aside: not a bill" description={doc.trashed_reason ?? undefined} />
          )}
          {doc.status === 'split' && (
            <Banner
              status="info"
              title="Its pages were moved to other documents"
              description="Nothing is left to review here. The original file is kept."
            />
          )}
          {detail.split_from && (
            <Banner
              status="info"
              title={`Split from ${detail.split_from.filename ?? 'another document'}`}
              description={
                <>
                  <Link href={`/inbox/${detail.split_from.id}`}>Open the rest of the file</Link>
                  {doc.status === 'inbox' && (
                    <span className="payvy-split-note">Undo puts these pages back where they came from.</span>
                  )}
                </>
              }
              endContent={
                doc.status === 'inbox' && can('document.unsplit') ? (
                  <Button label="Undo" size="sm" variant="secondary" clickAction={undoSplit} />
                ) : undefined
              }
            />
          )}
          {groups.length > 1 && !reading && (
            <p className="payvy-split-summary" role="note">
              <strong>This file has {invoiceCount} {invoiceCount === 1 ? 'invoice' : 'invoices'}.</strong>{' '}
              {splitMode === 'invoices'
                ? 'Arrange their pages in the invoice cards, then create them all at once, or review one at a time.'
                : splitMode === 'table'
                  ? 'Every invoice is listed with its pages and amount. Create them all at once, or review one at a time.'
                  : 'Tick the pages of one invoice and create its bill. The other pages stay here.'}
              {splitMode !== 'table' && (
                <> <button type="button" className={`payvy-text-button${splitMode === 'invoices' ? ' payvy-phone-only' : ''}`} onClick={() => { setSplitMode('invoices'); setMobileView('original'); }}>See all {invoiceCount} {invoiceCount === 1 ? 'invoice' : 'invoices'}</button></>
              )}
            </p>
          )}
          {parts.length > 0 && (
            <VStack gap={2}>
              <Text type="label">Split into</Text>
              <ul className="payvy-split-list" aria-label="Split into">
                {parts.map((p) => (
                  <li key={p.id}>
                    <Link href={`/inbox/${p.id}`}>{p.filename}</Link>
                    <Text type="supporting">{p.status === 'filed' ? 'Filed' : p.status === 'trashed' ? 'Not a bill' : 'To review'}</Text>
                  </li>
                ))}
              </ul>
            </VStack>
          )}

          {reading && <div role="status" className="payvy-reading-notice">Reading the invoice… Your original stays available while we check the details.</div>}
          {reading && !x && (
            <div aria-hidden="true" className="payvy-review-placeholder payvy-review-reading">
              <span className="payvy-skeleton payvy-skeleton-total" />
              {[0, 1, 2, 3, 4].map(n => <div key={n}><span className="payvy-skeleton payvy-skeleton-label" /><span className="payvy-skeleton payvy-skeleton-input" /></div>)}
            </div>
          )}
          {!x && !reading && doc.status === 'inbox' && (
            <Banner
              status="info"
              title="Not read yet"
              description={readerLocked ? 'Your agent reads it, or fill in the bill yourself.' : 'Read it with the model, or fill in the bill yourself.'}
              endContent={readerLocked ? <ReaderLocked /> : <Allowed command="document.extract"><Button label="Read it" size="sm" clickAction={readAgain} /></Allowed>}
            />
          )}
          {x?.status === 'failed' && !reading && doc.status === 'inbox' && (
            <Banner
              status="error"
              title="Reading it failed"
              description={x.error ?? undefined}
              endContent={readerLocked ? <ReaderLocked /> : <Allowed command="document.extract"><Button label="Try again" size="sm" clickAction={readAgain} /></Allowed>}
            />
          )}
          {latest?.out_of_date && x?.status === 'read' && !reading && doc.status === 'inbox' && (
            <Banner
              status="warning"
              title="Read before the pages were rearranged"
              description="These details were read from the pages as they were. Read it again to bring them up to date."
              endContent={readerLocked ? <ReaderLocked /> : <Allowed command="document.extract"><Button label="Read again" size="sm" clickAction={readAgain} /></Allowed>}
            />
          )}
          {!creditOnly && !receiptOnly && doc.status === 'inbox' && open.length > 0 && (
            <Banner
              status="warning"
              title={open.length === 1 ? "One thing to check" : `${open.length} things to check`}
              description={
                <ul className="payvy-issues">
                  {open.map((c) => (
                    <li key={c.check}>
                      <strong>{CHECK[c.check] ?? c.check}:</strong> {checkDetail(c, latest?.new_vendor?.name)}
                      {c.check === 'credit_memo_pages' && creditSection}
                    </li>
                  ))}
                </ul>
              }
            />
          )}
          {!creditInFooter &&
            (doc.status !== 'inbox' || creditOnly || !open.some(c => c.check === 'credit_memo_pages')) && creditSection}
          {doc.status === 'inbox' && hasBalanceAmounts && x?.draft && (
            <MetadataList>
              {x.draft.previous_balance_cents != null && (
                <MetadataListItem label="Previous balance">{money(x.draft.previous_balance_cents)}</MetadataListItem>
              )}
              {x.draft.payments_received_cents != null && (
                <MetadataListItem label="Payments received">{money(x.draft.payments_received_cents)}</MetadataListItem>
              )}
              {x.draft.total_cents != null && (
                <MetadataListItem label="This invoice">{money(x.draft.total_cents)}</MetadataListItem>
              )}
              {x.draft.amount_due_cents != null && (
                <MetadataListItem label="Amount due">{money(x.draft.amount_due_cents)}</MetadataListItem>
              )}
            </MetadataList>
          )}
          {doc.status === 'inbox' && balanceCheck?.ok && (
            <Banner status="info" title={CHECK.balance_adds_up} description={balanceCheck.detail} />
          )}
          {doc.status === 'inbox' && latest?.carried_balance && (
            <Banner
              status={latest.carried_balance.explained ? 'info' : 'warning'}
              title={latest.carried_balance.explained ? 'Carried balance is in Payvy' : 'Carried balance does not match open bills'}
              description={latest.carried_balance.detail}
            />
          )}

          {receiptOnly && doc.status === 'inbox' && (
            <ReceiptFiling
              key={x?.id ?? doc.id}
              documentId={doc.id}
              vendors={vendors}
              matchedVendorId={x?.vendor_match?.result === 'matched' ? x.vendor_match.vendor_id : undefined}
              readDate={x?.draft?.invoice_date ?? null}
              readTotalCents={x?.draft?.total_cents ?? null}
              onFiled={async () => {
                toast({ body: 'Receipt filed on the card charge' });
                if (embedded) onDone?.();
                else await load();
              }}
            />
          )}

          {!creditOnly && !receiptOnly && doc.status === 'inbox' && !(reading && !x) && (
            <fieldset disabled={!can('bill.create') || reviewBusy || reading} style={{ border: 0, padding: 0, margin: 0, minWidth: 0 }}><VStack gap={4}>
              <Field focusKey="vendor_name" onFocus={setFocus} copying={copying}>
                <Selector
                  label="Vendor"
                  isRequired
                  hasSearch
                  searchPlaceholder="Search vendors"
                  value={form.vendor_id || undefined}
                  onChange={(v) => {
                    if (v !== form.vendor_id) copying.chose('vendor_name');
                    setDeclinedAccount(null);
                    setDeclinedMarker(null);
                    set({ vendor_id: v });
                  }}
                  placeholder="Choose a vendor"
                  description={vendorNote}
                  options={vendors.map((v) => ({ value: v.id, label: v.name }))}
                />
              </Field>
              <Allowed command="vendor.marker_add">
                <VStack gap={2}>
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Button
                      label={fieldSelect.active === 'vendor' ? 'Cancel selection' : 'Select from invoice'}
                      size="sm"
                      variant={fieldSelect.active === 'vendor' ? 'primary' : 'secondary'}
                      isDisabled={hasViewerText === false}
                      onClick={() => {
                        if (fieldSelect.active === 'vendor') {
                          fieldSelect.cancel();
                        } else {
                          fieldSelect.start('vendor');
                          if (cards) setSplitMode('pages');
                          setMobileView('original');
                        }
                      }}
                    />
                    {hasViewerText === false && (
                      <Text type="supporting">
                        Select from invoice needs a PDF with selectable text; scanned pages don&apos;t have word positions yet.
                      </Text>
                    )}
                  </HStack>
                  {vendorSelection && (
                    <div className="payvy-marker-quote">
                      <Text>
                        Selected (page {vendorSelection.page}): <strong>“{vendorSelection.quote}”</strong>
                      </Text>
                      <Button
                        label="Clear"
                        size="sm"
                        variant="ghost"
                        onClick={() => {
                          fieldSelect.clear('vendor');
                          setDeclinedMarker(null);
                        }}
                      />
                    </div>
                  )}
                  {selectedQuoteError && (
                    <Banner status="warning" title={selectedQuoteError} />
                  )}
                  {vendorSelection && !selectedQuoteError && !chosenVendor && (
                    <Text type="supporting">Choose a vendor above to remember this text for it.</Text>
                  )}
                  {candidateMarker && chosenVendor && (
                    <CheckboxInput
                      label={`Remember this for ${chosenVendor.name}`}
                      description={
                        candidateMarker.source === 'printed_name'
                          ? `Save printed name “${candidateMarker.quote}” so future invoices match this vendor.`
                          : `Invoices printing “${candidateMarker.quote}” will match this vendor.`
                      }
                      value={rememberMarker}
                      onChange={(checked) => setDeclinedMarker(checked ? null : markerChoice)}
                    />
                  )}
                  {printedMarkerConflict && (
                    <Banner
                      status="warning"
                      title={`“${printedMarkerConflict.quote}” is already remembered for ${printedMarkerConflict.owner!.name}.`}
                    />
                  )}
                </VStack>
              </Allowed>
              {accountVendor && <CheckboxInput
                label={`Remember account ${printedAccount} for ${accountVendor.name}`}
                description="Invoices printing this account will match this vendor."
                value={rememberAccount}
                onChange={checked => setDeclinedAccount(checked ? null : accountChoice)}
              />}
              {form.vendor_id && otherOwners.length > 0 && <Banner status="warning"
                title={`Account ${printedAccount} is already on file for ${otherOwners.map(v => v.name).join(', ')}.`}
              />}
              {billReading?.new_vendor && !form.vendor_id && (<>
                {billReading.suggested_vendors?.map((v, i) => <Button key={v.id}
                  label={`Use ${v.name}`} size="sm" variant={i === 0 ? 'primary' : 'secondary'}
                  clickAction={() => {
                    setDeclinedAccount(`${billReading.extraction.id}/${v.id}`);
                    set({ vendor_id: v.id });
                  }}
                />)}
                <Button
                  label={`Add ${billReading.new_vendor.name} as a ${billReading.suggested_vendors?.length ? 'new ' : ''}vendor`}
                  size="sm"
                  variant="secondary"
                  clickAction={addVendor}
                />
              </>)}
              <Field focusKey="invoice_number" onFocus={setFocus} copying={copying}>
                <TextInput
                  label="Invoice number"
                  isRequired
                  value={form.invoice_number}
                  onChange={(v) => set({ invoice_number: v })}
                />
              </Field>
              <div className="payvy-review-dates">
                <Field focusKey="invoice_date" onFocus={setFocus} copying={copying}>
                  <DateInput
                    label="Invoice date"
                    isRequired
                    format="date"
                    value={iso(form.invoice_date)}
                    onChange={(v) => {
                      if ((v ?? '') !== form.invoice_date) copying.chose('invoice_date');
                      set({ invoice_date: v ?? '' });
                    }}
                  />
                </Field>
                <Field focusKey="due_date" onFocus={setFocus} copying={copying}>
                  <DateInput
                    label="Due"
                    format="date"
                    value={iso(form.due_date)}
                    onChange={(v) => {
                      if ((v ?? '') !== form.due_date) copying.chose('due_date');
                      set({ due_date: v ?? '' });
                    }}
                  />
                </Field>
              </div>
              {!form.due_date && (
                <Text type="supporting">No due date: the vendor's payment terms decide it.</Text>
              )}
              <Field focusKey="total" onFocus={setFocus} copying={copying}>
                <TextInput
                  label="Amount"
                  isRequired
                  value={form.amount}
                  onChange={(v) => set({ amount: v })}
                  placeholder="0.00"
                  status={form.amount && amountCents === null ? { type: 'error', message: 'Like 1,234.56' } : undefined}
                />
              </Field>
              <Field focusKey="po_number" onFocus={setFocus} copying={copying}>
                <TextInput label="Memo" value={form.memo} onChange={(v) => set({ memo: v })} />
              </Field>
              {billCustomDefs.length > 0 && (
                <CustomValuesEditor
                  defs={billCustomDefs}
                  entity="bill"
                  values={customDrafts}
                  onChange={setCustomDrafts}
                  disabled={!can('bill.create') || reviewBusy || reading}
                />
              )}

              {activeReview && currentReview && reviewDetail && <LineReview
                value={currentReview} onChange={setReviewPayload} detail={reviewDetail}
                dirty={reviewDirty} busy={reviewBusy} save={saveReview} summary={acceptSummary}
                evidence={item => {setEvidenceFocus(item);setCurrent(item.page);setFocus('evidence');setMobileView('original');}}
                canSummary={can('document.review_accept_summary')} source={i => setFocus(`line-${i}`)}
                newer={reviewDetail.extraction_id !== reviewExtraction} useNew={useNewReading} partial={partial || groups.length > 1} split={partial ? splitForReview : null}
              />}
              {!activeReview && lines && (
                <div className="payvy-lines">
                  <Text type="label">Lines</Text>
                  <table>
                    <thead>
                      <tr><th>Description</th><th>Amount</th></tr>
                    </thead>
                    <tbody>
                      {lines.map((l, i) => (
                        <tr key={i}><td>{l.description}</td><td>{money(l.amount_cents)}</td></tr>
                      ))}
                    </tbody>
                    {amountCents !== null && (
                      <tfoot>
                        <tr><th>Total</th><td>{money(amountCents)}</td></tr>
                      </tfoot>
                    )}
                  </table>
                </div>
              )}
              {!activeReview && latest?.bill_input?.lines && !lines && (
                <Text type="supporting">
                  The amount was changed, so the lines read from the document no longer add up and the bill is
                  entered without them.
                </Text>
              )}



            </VStack></fieldset>
          )}

          {doc.status !== 'inbox' && reviewDetail?.review && <section aria-label="Saved invoice review"><VStack gap={2}>
            <Text weight="semibold">Saved invoice review</Text>
            {reviewDetail.history.map(r => <Collapsible key={r.id} defaultIsOpen={false} trigger={<Text>Revision {r.version} · {r.created_by}</Text>}>
              <VStack gap={1}><Text>{r.payload.invoice_number} · {r.payload.total} {r.payload.currency}</Text>
              {r.payload.rows.map(row => <Text key={row.id}>{row.description || '(blank)'} — {row.amount || '(missing)'}{row.excluded_reason !== null ? ` · excluded: ${row.excluded_reason}` : ''}</Text>)}
              {r.summary_reason && <Text>Summary-only: {r.summary_reason}</Text>}</VStack>
            </Collapsible>)}
          </VStack></section>}
          {passed.length > 0 && (
            <Collapsible
              defaultIsOpen={false}
              trigger={
                <Text type="supporting">
                  ✓ {passed.length} check{passed.length === 1 ? '' : 's'} passed
                </Text>
              }
            >
              <ul className="payvy-issues payvy-passed">
                {passed.map((c) => (
                  <li key={c.check}>
                    {CHECK[c.check] ?? c.check}
                    {c.detail && c.check !== 'is_invoice' ? <Text type="supporting"> · {c.detail}</Text> : null}
                  </li>
                ))}
              </ul>
            </Collapsible>
          )}
          {pageHistory.length > 0 && (
            <VStack gap={2}>
              <Text type="label">Page history</Text>
              <ol className="payvy-page-history" aria-label="Page history">
                {pageHistory.map((h) => (
                  <li key={h.id}>
                    <Text>{historyLine(h, nameOf)}</Text>
                    <Text type="supporting">{date(h.at)}</Text>
                  </li>
                ))}
              </ol>
            </VStack>
          )}
          <details className="payvy-document-provenance"><summary>Document information</summary><p>{doc.source === 'email' ? 'Emailed' : 'Uploaded'} {date(doc.received_at)}</p>{x && <p>{x.provider === 'agent' ? `Read by your agent ${x.created_by}${x.model === 'unspecified' ? '' : ` (${x.model})`}` : `Read by ${x.model}`}</p>}</details>
        </VStack></div>
        {doc.status === 'inbox' && (can('bill.create') || (receiptOnly && can('card.attach_receipt'))) && <footer className="payvy-review-actions">
          {/* Beside Create bill, so it is read before the button is pressed. */}
          {!creditOnly && !receiptOnly && !cards && existingBill && amountCents !== null && (
            <div className="payvy-stack-notice"><Banner
              status="warning"
              title="Create bill will stack this copy on an existing bill"
              description={
                amountCents === existingBill.amount_cents
                  ? `Same invoice number and amount (${money(amountCents)}): a resend. It will be recorded on that bill, never payable twice.`
                  : `That bill carries ${money(existingBill.amount_cents)}; this copy carries ${money(amountCents)}: a revision. That bill can't be paid until a person accepts or rejects the revision.`
              }
              endContent={
                <HStack gap={2}>
                  <Link href={`/bills/${existingBill.id}`}>Open that bill</Link>
                  <Button label="It's a separate bill" size="sm" clickAction={() => create(true)} />
                </HStack>
              }
            /></div>
          )}
          {creditOnly ? creditSection : receiptOnly ? null : cards ? <div className="payvy-review-primary"><div><strong>Create the bills from the invoice {splitMode === 'table' ? 'table' : 'cards'}</strong><p>Use Create {invoiceCount} bills there, or Review this one on a {splitMode === 'table' ? 'row' : 'card'} to make one bill at a time.</p></div></div> : <div className="payvy-review-primary"><div><strong>{!canCreate ? activeReview ? 'Save and resolve the invoice review' : 'Complete the details' : open.length ? 'Review the checks above' : 'Ready for your review'}</strong><p>{missing.length
                  ? `To create the bill, ${missing.join(' and ')}.`
                  : visible.length > 1 && picked.length === 0
                    ? 'Tick the pages for this bill.'
                    : partial
                      ? `${describePages(picked)} ${picked.length === 1 ? 'becomes' : 'become'} a bill. The other pages stay in To review.`
                      : 'The bill will follow your workflow.'}</p></div><Button
              label={createLabel}
              variant="primary"
              isDisabled={!canCreate || reading || reviewBusy}
              clickAction={() => create()}
            /></div>}
          <div className="payvy-review-secondary">{x && (readerLocked ? <ReaderLocked /> : <Allowed command="document.extract"><Button label="Read again" variant="ghost" size="sm" isDisabled={reading} clickAction={readAgain} /></Allowed>)}<Button label="Not a bill" variant="ghost" size="sm" isDisabled={reading} onClick={() => setTrashing(true)} /></div>
        </footer>}
      </section>
      <section className="payvy-review-original" aria-label="Original document">
        {detail.bill_batch && <BatchProgress batch={detail.bill_batch} />}
        {groups.length > 1 && (
          <div className="payvy-split-mode payvy-view-switch">
            <SegmentedControl label="Show the file as" value={splitMode} onChange={(v) => setSplitMode(v as 'invoices' | 'pages' | 'table')}>
              <SegmentedControlItem value="invoices" label="Invoices" aria-keyshortcuts="I" icon={<Kbd keys="i" aria-hidden />} />
              <SegmentedControlItem value="pages" label="Pages" aria-keyshortcuts="P" icon={<Kbd keys="p" aria-hidden />} />
              <SegmentedControlItem value="table" label="List" aria-keyshortcuts="L" icon={<Kbd keys="l" aria-hidden />} />
            </SegmentedControl>
          </div>
        )}
        {groups.length > 1 && splitMode !== 'pages' ? (
          <SplitView
            view={splitMode === 'table' ? 'table' : 'cards'}
            key={`${doc.id}-${detail.pages.version}-${latest?.extraction.id ?? ''}`}
            detail={detail}
            invoices={groups}
            vendorName={x?.draft?.vendor_name ?? null}
            canCreate={!creditOnly && can('bill.create') && can('document.split')}
            onReview={(pages, read) => {
              setSelected(new Set(pages));
              if (read) setForm((f) => withInvoice(f, read));
              setSplitMode('pages');
              setCurrent(pages[0] ?? null);
              setMobileView('details');
            }}
            onOpenPage={(p) => {
              setSplitMode('pages');
              setCurrent(p);
            }}
            onCount={setSplitCount}
            onDone={() => void load()}
          />
        ) : (<>
        <PageStrip
          documentId={doc.id}
          contentType={doc.content_type}
          pages={detail.pages}
          onChange={arranged}
          onStale={refresh}
          {...(picking ? { selected, onSelect: setSelected } : {})}
          isOpen={thumbnailsOpen}
          onOpenChange={showThumbnails}
          current={current}
          onPick={setCurrent}
        />
        <div className="payvy-review-viewer">
          <DocumentViewer
            documentId={doc.id}
            contentType={doc.content_type}
            highlights={highlights}
            focus={focus}
            sources={detail.pages.sources}
            arrangement={detail.pages.arrangement}
            copy={{ onCopy: copying.onCopy, onHasText: handleHasText }}
            selecting={fieldSelect.viewer({ vendor: 'Vendor' }, () => setMobileView('details'))}
            paging={{
              current,
              onCurrentChange: setCurrent,
              letters: !embedded,
              extra: (ref) =>
                picking && visible.length > 1 ? (
                  <span className="payvy-viewer-attach">
                    <CheckboxInput
                      label={`Include page ${ref.page} in bill`}
                      size="sm"
                      value={selected.has(ref.page)}
                      onChange={(on) => tick(ref.page, on)}
                    />
                  </span>
                ) : null,
            }}
          />
        </div>
        </>)}
      </section>
      </div>

      {copying.ui}

      {trashing && (
        <ReasonDialog
          title="Not a bill"
          subtitle="It leaves the inbox; the file is kept."
          actionLabel="Set aside"
          isRequired
          onClose={() => setTrashing(false)}
          onSubmit={async (reason) => {
            await run('document.trash', { document_id: doc.id, reason });
            toast({ body: `${doc.filename} set aside` });
            if (onDone) onDone(); else navigate('/inbox');
          }}
        />
      )}
    </div>
  );
}

/** The form for one of several invoices: its number and total, where read. */
function withInvoice(form: Form, g: SuggestedInvoice): Form {
  return {
    ...form,
    ...(g.invoice_number ? { invoice_number: g.invoice_number } : {}),
    ...(g.total_cents ? { amount: dollars(g.total_cents) } : {}),
  };
}

/**
 * Focusing a form field finds the value it came from on the page. It also
 * takes text clicked on the page: pasted when something was copied, or, when
 * it was focused last, the next text clicked.
 */
function Field({
  focusKey,
  onFocus,
  copying,
  children,
}: {
  focusKey: FillKey;
  onFocus: (key: string) => void;
  copying: ClickToCopy;
  children: ReactNode;
}) {
  const { onFocusCapture, ...props } = copying.field(focusKey);
  return (
    <div
      style={{ flex: 1, minWidth: 0 }}
      {...props}
      onFocusCapture={() => {
        onFocus(focusKey);
        onFocusCapture();
      }}
    >
      {children}
      {copying.receiving === focusKey && (
        <span className="payvy-copy-hint" aria-hidden="true">Click text on the document to fill</span>
      )}
    </div>
  );
}

interface SiteOfferDetail {
  bill: { vendor_id: string };
  purchase_orders: { site_offer?: SiteOffer };
}

interface ReceiptChargeOption {
  id: string;
  last_four: string;
  amount_cents: number;
  status: 'pending' | 'posted' | 'reversed';
  charged_at: string;
  receipt_document_id?: string | null;
  bills?: { invoice_number: string }[];
}

function ReceiptFiling({
  documentId,
  vendors,
  matchedVendorId,
  readDate,
  readTotalCents,
  onFiled,
}: {
  documentId: string;
  vendors: Vendor[];
  matchedVendorId?: string;
  readDate: string | null;
  readTotalCents: number | null;
  onFiled: () => Promise<void>;
}) {
  const [vendorId, setVendorId] = useState(matchedVendorId ?? '');
  const [charges, setCharges] = useState<ReceiptChargeOption[] | null>(null);
  const [chargeId, setChargeId] = useState<string | undefined>();
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [filing, setFiling] = useState(false);

  useEffect(() => {
    if (!vendorId) {
      setCharges(null);
      setChargeId(undefined);
      return;
    }
    let live = true;
    setLoading(true);
    setError(null);
    setChargeId(undefined);
    run<{ charges: ReceiptChargeOption[] }>('card.charges', { vendor_id: vendorId })
      .then((r) => {
        if (!live) return;
        const available = r.result.charges.filter(
          (c) => !c.receipt_document_id && c.status !== 'reversed' && c.amount_cents > 0,
        );
        setCharges(available);
      })
      .catch((e: unknown) => {
        if (live) setError(e instanceof Error ? e.message : String(e));
      })
      .finally(() => {
        if (live) setLoading(false);
      });
    return () => {
      live = false;
    };
  }, [vendorId]);

  const options = (charges ?? []).map((c) => {
    const invs = c.bills?.map((b) => b.invoice_number).filter(Boolean).join(', ');
    const parts = [date(c.charged_at), money(c.amount_cents), `••${c.last_four}`, invs].filter(Boolean);
    return { value: c.id, label: parts.join(' · ') };
  });

  return (
    <VStack gap={3}>
      {(readDate || readTotalCents != null) && (
        <MetadataList>
          {readDate && <MetadataListItem label="Receipt date">{date(readDate)}</MetadataListItem>}
          {readTotalCents != null && <MetadataListItem label="Total">{money(readTotalCents)}</MetadataListItem>}
        </MetadataList>
      )}
      <Selector
        label="Vendor"
        hasSearch
        searchPlaceholder="Search vendors"
        placeholder="Choose a vendor"
        value={vendorId || undefined}
        onChange={setVendorId}
        options={vendors.map((v) => ({ value: v.id, label: v.name }))}
      />
      {error && <Banner status="error" title={error} />}
      {vendorId && loading && <Text type="supporting">Loading card charges…</Text>}
      {vendorId && !loading && charges && charges.length === 0 && (
        <Text type="supporting">No card charges without a receipt for this vendor.</Text>
      )}
      {vendorId && !loading && options.length > 0 && (
        <Selector
          label="Card charge"
          placeholder="Choose a charge"
          value={chargeId}
          onChange={setChargeId}
          options={options}
        />
      )}
      <Allowed command="card.attach_receipt">
        <HStack gap={2}>
          <Button
            label="File on a charge"
            variant="primary"
            isDisabled={!chargeId || filing}
            clickAction={async () => {
              if (!chargeId) return;
              setFiling(true);
              setError(null);
              try {
                await run('card.attach_receipt', { charge_id: chargeId, document_id: documentId });
                await onFiled();
              } catch (e) {
                setError(e instanceof Error ? e.message : String(e));
              } finally {
                setFiling(false);
              }
            }}
          />
        </HStack>
      </Allowed>
    </VStack>
  );
}

function FiledInvoiceSite({ billId }: { billId: string }) {
  const [detail, setDetail] = useState<SiteOfferDetail>();
  const [revision, setRevision] = useState(0);
  const [error, setError] = useState('');
  useEffect(() => {
    let live = true;
    run<SiteOfferDetail>('bill.get', { bill_id: billId }).then(
      ({ result }) => { if (live) setDetail(result); },
      (e: Error) => { if (live) setError(e.message); },
    );
    return () => { live = false; };
  }, [billId, revision]);

  if (error) return <Banner status="error" title={error} />;
  if (!detail?.purchase_orders.site_offer) return null;
  return (
    <InvoiceSiteAction
      billId={billId}
      vendorId={detail.bill.vendor_id}
      offer={detail.purchase_orders.site_offer}
      refresh={() => {
        setDetail(undefined);
        setRevision(n => n + 1);
      }}
    />
  );
}
