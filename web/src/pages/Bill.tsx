import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { InvoiceSiteAction, type SiteOffer } from '../sites/SiteEditor';
import type { ReviewPayload } from '../documents/LineReview';
import { toSystemClipboard } from '../documents/clickToCopy';
import { SupportingDocuments, type SupportingDocument } from '../bills/SupportingDocuments';
import { BillActivity, type BillEvent } from '../bills/BillActivity';
import { Allowed, useAccessVersion, useCan } from '../permissions';
import { Fragment, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useLocation, useNavigate, useParams, useSearchParams } from 'react-router';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Heading } from '@astryxdesign/core/Heading';
import { Link } from '@astryxdesign/core/Link';
import { HStack } from '@astryxdesign/core/HStack';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Tab, TabList } from '@astryxdesign/core/TabList';
import { Table, pixel, proportional, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { ApiError, preview as previewCommand, run } from '../api/client';
import type { PoMatchApplyInput } from '../api/commands.gen';
import { Page } from '../Page';
import { type ReleaseContext, billStatus } from '../status';
import { ReasonDialog } from '../inbox/ReasonDialog';
import { matchCheckCount, matchCheckInterval, shouldCheckCreditBill } from '../credits/billMatch';
import { ApplyCredit, CreditCard } from '../credits/BillCredits';
import type { BillCredits } from '../credits/types';
import { DisputeCard, DisputeDialog, type Dispute } from '../bills/Dispute';
import { VendorMessages } from '../bills/VendorMessages';
import { cardFunding, type FundingMode } from '../cards/funding';
import { ReleaseDialog } from '../inbox/ReleaseDialog';
import { METHOD, type Bill as BillT } from '../inbox/types';
import { DueText } from '../Due';
import { date, money, moneyIn, cents as toCents, dollars } from '../money';
import { DocumentViewer, type PageRef, type SourceFiles } from '../viewer/DocumentViewer';
import { highlightsOf, type CarriedBalanceNotice, type DocumentDetail, type Read } from '../documents/types';
import { ReadFields } from '../documents/ReadFields';
import { PageRuleOfferBanner, type PageRuleOfferItem } from '../documents/PageRuleOffer';
import { waitingOnOthers, type ApprovalTurn } from '../approval';
import { usePageTitle } from '../title';
import {
  CustomDetailsCard,
  type CustomFieldDef,
  type ProjectedCustomField,
} from '../customFields/CustomFields';

interface Step {
  id: string;
  describe: string;
  state: 'done' | 'active' | 'pending' | 'skipped';
  at?: string;
  reason?: string;
  rule_cause?: { rule: string; action: string } | null;
}

interface CheckedLocation {
  field: string;
  quote: string;
  page: number;
  grounded: boolean;
  status: string;
  matched_po_number?: string | null;
  reason?: string | null;
}

interface PoSuggestion {
  id: string;
  bill_id: string;
  po_id: string | null;
  po_number: string | null;
  verified: boolean;
  evidence: { locations?: CheckedLocation[]; discarded_ungrounded?: number };
  reason: string | null;
  status: 'open' | 'applied' | 'accepted' | 'rejected' | 'superseded';
  model: string | null;
}

/** A bill line as stored: description and quantities exactly as printed or entered. */
interface BillLine {
  description: string;
  amount_cents: number;
  account?: string | null;
  quantity?: string | number | null;
  unit?: string | null;
  unit_price_cents?: number | null;
}

interface Detail extends ReleaseContext, BillCredits {
  invoice_review_pages_changed: boolean;
  invoice_review?: { id:string; version:number; document_id:string; created_by:string; summary_reason:string | null; payload:ReviewPayload } | null;
  bill: BillT & { released_at: string | null; created_by: string; created_at: string };
  lines: BillLine[];
  progress: ({
    status: string;
    waiting_on?: string[];
    steps?: Step[];
    rule_cause?: { rule: string; action: string } | null;
    flags?: { rule: string; reason: string }[];
    pay_by?: { rule: string; date: string }[];
    no_transfers?: { rule: string; reason: string }[];
  } & Record<string, unknown>) | string | null;
  visible_to_vendor?: { status: string; label: string };
  approvals: { step_id: string; actor: string; at: string }[];
  /** While it waits for approval: whether you can give it, and who else can. */
  approval?: ApprovalTurn | null;
  can_release: boolean;
  dispute?: Dispute | null;
  invoiced_cents?: number;
  disputed_cents?: number;
  payable_cents?: number;
  card_charge?: {
    id: string;
    last_four: string;
    amount_cents: number;
    status: 'pending' | 'posted' | 'reversed';
    charged_at: string;
    rule: string | null;
    link: string | null;
    bills: { bill_id: string; invoice_number: string; bill_state: string; amount_cents: number }[];
    receipt_document_id: string | null;
    receipt_filename: string | null;
  } | null;
  card_funding?: { state:string; created_at:string } | null;
  card_funding_recall?: { id: string; po_number: string; reason: string; recalled_at: string } | null;
  card_on_file?: {
    card: { last_four: string; nickname: string | null; funding?: FundingMode } | null;
    ambiguous_cards: { last_four: string; nickname: string | null }[];
  };
  group?: {
    id: string;
    total_cents: number;
    bills: { bill_id: string; invoice_number: string | null; amount_cents: number }[];
  } | null;
  payments: {
    id: string;
    status: string;
    method: string | null;
    amount_cents: number;
    created_at: string;
    external_ref?: string | null;
    request_id?: string | null;
    transaction_id?: string | null;
    nacha_batch_id?: string | null;
  }[];
  outside_payment?: {
    state: 'awaiting_confirmation' | 'awaiting_release' | 'paid' | 'live_payment_conflict' | 'ambiguous';
    po_number: string;
    effective?: boolean;
    message?: string | null;
    declaration?: {
      id: string;
      po_id: string;
      amount_cents: number;
      method: string;
      paid_on: string;
      reference: string | null;
      note: string;
      declared_by: string;
      status: string;
    };
    declarations?: { id: string; amount_cents: number; method: string; paid_on: string; declared_by: string }[];
  } | null;
  purchase_orders: {
    site_offer?: SiteOffer;
    site?: { id: string; name: string; vendor_id: string } | null;
    /** Purchase orders are on for the company; off hides this section. */
    enabled: boolean;
    /** The caller may permit the exception: an admin who didn't prepare the bill. */
    can_override: boolean;
    /** Who permitted the exception that currently makes it payable. */
    overridden_by: string | null;
    covered_cents: number;
    uncovered_cents: number;
    allocations: (PoLocation & {
      allocation_id: string;
      po_id: string;
      po_number: string | null;
      amount_cents: number;
      state: string;
      kind: string;
      po_funded?: boolean;
      po_funding_state?: 'funded' | 'held' | 'partial' | 'none';
    })[];
    /** Whether the customer has paid for this bill, and by which route. */
    customer_funded?: boolean;
    funding_state?: 'funded' | 'held' | 'partial' | 'none';
    funded_by?: 'signal' | 'purchase_orders' | null;
    /** Customer funding was withdrawn after release/payment (notice only). */
    funding_withdrawn?: { reason: string | null } | null;
    diagnosis?: {
      site?: { id: string; name: string; pos: { id: string; po_number: string }[] };
      outcome: 'matched' | 'not_matched';
      reason?: string;
      candidate_count?: number;
      po_number?: string | null;
      other_po_number?: string | null;
      unbilled_cents?: number | null;
      rule?: string;
    } | null;
    suggestion?: PoSuggestion | null;
    applied_suggestion?: PoSuggestion | null;
    matching_note?: string | null;
    exception: { kind: string; excess_cents: number; detail: string } | null;
    /** Every standing exception, each with its own permitted state. */
    exceptions: { kind: string; excess_cents: number; detail: string; overridden: boolean; overridden_by: string | null }[];
    overridden: boolean;
    /** Policy findings that show beside the bill without blocking it. */
    notices: { kind: string; po_number: string | null; detail: string }[];
    quantity_lines: { po_number: string; description: string; unit: string | null; ordered: string; billed: string; remaining: string; unit_price_cents: number | null }[];
    quantity_findings: { kind: string; detail: string; po_number: string }[];
    policy: { over_period: string; quantity_matching: string; paid_outside?: string; matching?: string; funding_counts?: 'settled' | 'held'; version: number | null };
  };
  arrivals: {
    id: string;
    document_id: string | null;
    amount_cents: number;
    invoice_number: string;
    received_by: string;
    received_at: string;
    decision: 'none' | 'pending' | 'accepted' | 'rejected' | 'superseded';
    decided_by: string | null;
  }[];
  received_count: number;
  pending_revision: {
    arrival_id: string;
    amount_cents: number;
    current_amount_cents: number;
    received_at: string;
    received_by: string;
  } | null;
  carried_balance?: CarriedBalanceNotice | null;
  supporting_documents: SupportingDocument[];
  documents: { id: string; filename: string; content_type: string }[];
  /** The page arrangement of its document the bill pinned. */
  arrangement: { sources?: SourceFiles; version: number; pages: PageRef[] | null } | null;
  history: BillEvent[];
  custom?: Record<string, unknown>;
  custom_fields?: ProjectedCustomField[];
  missing_required_custom?: { key: string; label: string }[];
}

const STEP_STATE: Record<Step['state'], { label: string; variant: 'success' | 'info' | 'neutral' }> = {
  done: { label: 'Done', variant: 'success' },
  active: { label: 'Now', variant: 'info' },
  pending: { label: 'Next', variant: 'neutral' },
  skipped: { label: 'Skipped', variant: 'neutral' },
};

type BillTab = 'details' | 'purchase-orders' | 'activity' | 'vendor';

export function BillPage() {
  const access = useAccessVersion();
  const can = useCan();
  const { id } = useParams<{ id: string }>();
  const location = useLocation();
  const navigate = useNavigate();
  const [params, setParams] = useSearchParams();
  const initialOffers = (location.state as { pageRuleOffers?: PageRuleOfferItem[] } | null)?.pageRuleOffers ?? [];
  const [pageRuleOffers, setPageRuleOffers] = useState<PageRuleOfferItem[]>(initialOffers);
  const [detail, setDetail] = useState<Detail | null>(null);
  const [customDefs, setCustomDefs] = useState<CustomFieldDef[]>([]);
  usePageTitle(detail ? `${detail.bill.vendor_name} ${detail.bill.invoice_number}` : 'Bill');
  const [read, setRead] = useState<Read | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [focus, setFocus] = useState<string | null>(null);
  const [open, setOpen] = useState<'release' | 'reject' | 'dispute' | 'apply' | null>(null);
  const [copiedText, setCopiedText] = useState<string | null>(null);
  const [viewerText, setViewerText] = useState<{documentId: string; text: string}>();
  const rememberText = useCallback((documentId: string, text: string) => {
    setViewerText(previous => previous?.documentId === documentId && previous.text === text ? previous : {documentId, text});
  }, []);
  const onCopyRef = useRef<((text: string) => void) | null>(null);
  const toast = useToast();

  const billRequest = useRef(0);
  const [matchChecks, setMatchChecks] = useState(0);
  const loadBill = useCallback(async (afterCredit = false) => {
    if (!id) return;
    const request = ++billRequest.current;
    try {
      const { result } = await run<Detail>('bill.get', { bill_id: id });
      if (request !== billRequest.current) return;
      setDetail(result);
      setError(null);
      if (result.bill.state !== 'open' || result.bill.released_at ||
          !result.purchase_orders.enabled || result.purchase_orders.allocations.length) {
        setMatchChecks(0);
      } else if (afterCredit) {
        setMatchChecks(matchCheckCount);
      }
      return result;
    } catch (e) {
      if (request === billRequest.current) setError(e instanceof Error ? e.message : String(e));
    }
  }, [id]);

  useEffect(() => {
    if (matchChecks <= 0) return;
    const timer = window.setTimeout(() => {
      setMatchChecks(left => left - 1);
      void loadBill();
    }, matchCheckInterval);
    return () => window.clearTimeout(timer);
  }, [matchChecks, loadBill]);

  const load = useCallback(async (afterCredit = false) => {
    const result = await loadBill(afterCredit);
    if (!result) return;
    const doc = result.documents[0];
    if (doc) {
      run<DocumentDetail>('document.get', { document_id: doc.id })
        .then((d) => setRead(d.result.extractions[0]?.extraction.answer ?? null))
        .catch(() => setRead(null));
    }
    run<{ custom_fields: CustomFieldDef[] }>('custom_field.list', { include_retired: true, applies_to: 'bill' })
      .then((r) => setCustomDefs(r.result.custom_fields))
      .catch(() => {});
  }, [loadBill]);
  useEffect(() => {
    const incoming = (location.state as { pageRuleOffers?: PageRuleOfferItem[] } | null)?.pageRuleOffers;
    if (incoming && incoming.length > 0) {
      setPageRuleOffers(incoming);
      // Clear router state so reloading the bill doesn't re-show the one-time offer.
      navigate(`${location.pathname}${location.search}`, { replace: true, state: null });
    } else if (!incoming) {
      setPageRuleOffers([]);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id]);
  useEffect(() => {
    setOpen(null);
    setMatchChecks(0);
    void load(!!id && shouldCheckCreditBill(id));
    return () => { billRequest.current++; };
  }, [load, id, access]);

  const highlights = useMemo(() => highlightsOf(read), [read]);

  if (error)
    return (
      <Page title="Bill">
        <Banner status="error" title="Couldn't load this bill" description={error} />
      </Page>
    );
  if (!detail)
    return (
      <Page title="">
        <Spinner label="Loading the bill" />
      </Page>
    );

  const b = detail.bill;
  const p = detail.progress;
  const status = typeof p === 'string' ? p : (p?.status ?? b.state);
  const steps = typeof p === 'object' && p ? (p.steps ?? []) : [];
  const doc = detail.documents[0];

  async function decideRevision(accept: boolean) {
    try {
      await run(accept ? 'bill.revision_accept' : 'bill.revision_reject', { bill_id: b.id });
      toast({
        body: accept
          ? `Revision accepted: ${b.vendor_name} ${b.invoice_number} now carries the latest amount`
          : `Revision rejected: ${b.vendor_name} ${b.invoice_number} keeps its amount`,
      });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function recheckPayment(paymentId: string) {
    try {
      const r = await run<{ payment: { status: string } }>('payment.recheck', { payment_id: paymentId });
      toast({ body: `The bank reports this payment as ${r.result.payment.status.replaceAll('_', ' ')}` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function approve() {
    try {
      await run('bill.approve', { bill_id: b.id });
      toast({ body: `Approved ${b.vendor_name} ${b.invoice_number}` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  const isOpen = !['paid', 'released', 'rejected', 'void'].includes(status);
  const badge = billStatus(status, detail);
  const po = detail.purchase_orders;
  const poOn = po.enabled;
  const siteAction = po.site_offer && can('site.create') &&
    <InvoiceSiteAction key={`site-offer-${b.id}`} billId={b.id} vendorId={b.vendor_id} offer={po.site_offer} refresh={load} />;
  const openSuggestion = Boolean(po.suggestion && po.suggestion.po_id);
  const hasUnpermittedException = po.exceptions.some((e) => !e.overridden);
  const poNeedsPerson =
    poOn && isOpen && (po.uncovered_cents > 0 || openSuggestion || hasUnpermittedException);
  const poTabLabel =
    isOpen && po.uncovered_cents > 0
      ? `Purchase orders · ${money(po.uncovered_cents)} uncovered`
      : isOpen && hasUnpermittedException
        ? 'Purchase orders · Exception'
        : isOpen && openSuggestion
          ? 'Purchase orders · Suggestion'
          : 'Purchase orders';

  const rawTab = params.get('tab');
  const tab: BillTab =
    rawTab === 'purchase-orders' && poOn
      ? 'purchase-orders'
      : rawTab === 'activity'
        ? 'activity'
        : rawTab === 'vendor'
          ? 'vendor'
          : 'details';

  function selectTab(next: string) {
    setParams(next === 'details' ? {} : { tab: next }, { replace: true });
  }

  function closeApply() {
    setOpen(null);
    if (params.has('applyCredit')) {
      const next = new URLSearchParams(params);
      next.delete('applyCredit');
      setParams(next, { replace: true });
    }
  }

  const side = (
    <VStack gap={5} padding={5}>
      <VStack gap={2}>
        <HStack gap={2} vAlign="center" wrap="wrap">
          <Heading level={1}>{b.vendor_name}</Heading>
          <Badge label={badge.label} variant={badge.variant} />
          {po.funding_state === 'funded' && <Badge label="Funded" variant="success" />}
          {po.funding_state === 'held' && <Badge label="Held" variant="info" />}
          {po.funding_state === 'partial' && <Badge label="Part funded" variant="warning" />}
          {detail.visible_to_vendor && (
            <Text type="supporting">Visible to vendor as: {detail.visible_to_vendor.label}</Text>
          )}
          {detail.outside_payment && (
            <Badge
              label="Paid outside Payvy"
              variant={detail.outside_payment.state === 'paid' ? 'success' : detail.outside_payment.state === 'ambiguous' || detail.outside_payment.state === 'live_payment_conflict' ? 'warning' : 'info'}
            />
          )}
        </HStack>
        <Text type="supporting">
          Invoice {b.invoice_number} · <Link href={`/vendors/${b.vendor_id}`}>Vendor details</Link>
          {po.site && <> · <Link href={`/vendors/${b.vendor_id}/sites/${po.site.id}`}>{po.site.name}</Link></>}
        </Text>
        {(detail.received_count > 1 || detail.pending_revision) && (
          <HStack gap={2} vAlign="center" wrap="wrap">
            {detail.received_count > 1 && <Badge label={`Sent ${detail.received_count}×`} variant="info" />}
            {detail.pending_revision && <Badge label="Revised" variant="warning" />}
          </HStack>
        )}
        <Text size="xl" weight="semibold" hasTabularNumbers>
          {moneyIn(b.amount_cents, b.currency)}
        </Text>
      </VStack>

      {typeof p === 'object' && p?.rule_cause && (
        <Banner
          status={status === 'awaiting_release' || status === 'awaiting_approval' ? 'warning' : 'info'}
          title={
            typeof p.reason === 'string' && p.reason
              ? p.reason
              : `Waiting on rule ${p.rule_cause.rule}`
          }
          description={`Applied by workflow rule "${p.rule_cause.rule}" (${p.rule_cause.action}).`}
        />
      )}

      {typeof p === 'object' && !p?.rule_cause && typeof p?.reason === 'string' && !detail.outside_payment && (
        <Banner
          status={detail.card_funding_recall ? 'warning' : 'info'}
          title={p.reason}
          description={
            detail.card_funding_recall
              ? "The card's room was lowered before the vendor charged. Review customer funding before releasing this bill again."
              : 'Its workflow pays automatically, but a person releases bills over the limit.'
          }
        />
      )}

      {typeof p === 'object' && Array.isArray(p?.no_transfers) && p.no_transfers.length > 0 && !p.rule_cause && (
        <Banner
          status="info"
          title={`No bank transfer (rule ${p.no_transfers[0]!.rule})`}
          description={`${p.no_transfers[0]!.reason}. Releasing this bill sends no bank transfer; mark it paid after paying elsewhere.`}
        />
      )}

      {typeof p === 'object' && Array.isArray(p?.flags) && p.flags.length > 0 && (
        <VStack gap={2}>
          {p.flags.map((fl, i) => (
            <Banner
              key={`${fl.rule}-${i}`}
              status="warning"
              title={`Flagged by rule ${fl.rule}`}
              description={fl.reason}
            />
          ))}
        </VStack>
      )}

      {typeof p === 'object' && Array.isArray(p?.pay_by) && p.pay_by.length > 0 && (
        <Banner
          status="info"
          title={`Pay by ${p.pay_by[0]!.date} (rule ${p.pay_by[0]!.rule})`}
          description="Target payment date from a workflow rule. Never pays automatically on its own."
        />
      )}

      {detail.outside_payment && (
        <Banner
          status={
            detail.outside_payment.state === 'paid'
              ? 'success'
              : detail.outside_payment.state === 'ambiguous' || detail.outside_payment.state === 'live_payment_conflict'
                ? 'warning'
                : 'info'
          }
          title={
            detail.outside_payment.state === 'awaiting_confirmation'
              ? `Paid outside Payvy per declaration on ${detail.outside_payment.po_number} — waiting for confirmation`
              : detail.outside_payment.state === 'awaiting_release'
                ? `Paid outside Payvy per declaration on ${detail.outside_payment.po_number} — waiting for release`
                : detail.outside_payment.state === 'paid'
                  ? `Paid outside Payvy per declaration on ${detail.outside_payment.po_number} — paid`
                  : detail.outside_payment.state === 'live_payment_conflict'
                    ? `Paid outside Payvy declaration on ${detail.outside_payment.po_number} — bank payment in flight`
                    : `Unmatched paid-outside declaration on ${detail.outside_payment.po_number}`
          }
          description={
            detail.outside_payment.state === 'awaiting_confirmation'
              ? 'Release is blocked until another person confirms or withdraws the declaration on the PO.'
              : detail.outside_payment.state === 'awaiting_release'
                ? 'Releasing this bill sends no payment and marks it paid immediately.'
                : detail.outside_payment.state === 'paid'
                  ? `Settled via ${detail.outside_payment.declaration?.method ?? 'outside payment'} on ${detail.outside_payment.declaration?.paid_on ?? ''}${detail.outside_payment.declaration?.reference ? ` (ref ${detail.outside_payment.declaration.reference})` : ''}; no bank transfer was sent.`
                  : detail.outside_payment.state === 'live_payment_conflict'
                    ? (detail.outside_payment.message ?? 'A bank payment is already in flight or sent for this bill; resolve manually.')
                    : 'Automatic payment is blocked because an unmatched outside-payment declaration exists on this PO; review the PO to resolve it.'
          }
        />
      )}

      {pageRuleOffers.length > 0 && (
        <PageRuleOfferBanner offers={pageRuleOffers} onUpdate={setPageRuleOffers} />
      )}

      {detail.invoice_review_pages_changed && <Banner status="warning" title="Pages changed after line review" description="The source pages changed after this review was saved. The reviewed lines and bill amounts are unchanged. Check the current pages and page-change history before approving." />}

      {detail.carried_balance && (
        <Banner
          status={detail.carried_balance.explained ? 'info' : 'warning'}
          title={detail.carried_balance.explained ? 'Carried balance is in Payvy' : 'Carried balance does not match open bills'}
          description={detail.carried_balance.detail}
        />
      )}

      {detail.pending_revision && isOpen && (
        <VStack gap={2}>
          <Banner
            status="warning"
            title="Revised invoice received"
            description={`This bill carries ${money(detail.pending_revision.current_amount_cents)}; the copy received ${date(detail.pending_revision.received_at)} carries ${money(detail.pending_revision.amount_cents)}. It can't be paid until a person accepts or rejects the revision.`}
          />
          <HStack gap={2} wrap="wrap">
            <Allowed command="bill.revision_accept"><Button label="Accept revision" variant="primary" clickAction={() => decideRevision(true)} /></Allowed>
            <Allowed command="bill.revision_reject"><Button label="Reject revision" variant="ghost" clickAction={() => decideRevision(false)} /></Allowed>
          </HStack>
        </VStack>
      )}

      {isOpen && (
        <HStack gap={2} wrap="wrap">
          {status === 'awaiting_approval' && detail.approval?.can_approve !== false && (
            <Allowed command="bill.approve"><Button label="Approve" variant="primary" clickAction={approve} /></Allowed>
          )}
          {status === 'awaiting_release' && detail.can_release && <Allowed command="bill.release"><Button label="Pay…" variant="primary" onClick={() => setOpen('release')} /></Allowed>}
          <Allowed command="bill.reject"><Button label="Reject" variant="ghost" onClick={() => setOpen('reject')} /></Allowed>
          {!detail.dispute || detail.dispute.status === 'closed' ? (
            <Allowed command="bill.dispute"><Button label="Pay a different amount" variant="ghost" onClick={() => setOpen('dispute')} /></Allowed>
          ) : null}
        </HStack>
      )}
      {status === 'awaiting_approval' && detail.approval && !detail.approval.can_approve && (
        <Banner status="info" title="Waiting on someone else" description={waitingOnOthers(detail.approval)} />
      )}

      {detail.dispute && (
        <DisputeCard dispute={detail.dispute} invoiced={detail.invoiced_cents ?? b.amount_cents}
          documents={detail.documents} onChanged={() => void load()} />
      )}

      <CreditCard key={b.id} detail={detail} onApply={() => setOpen('apply')} onChanged={() => void load(true)} />

      <TabList value={tab} onChange={selectTab} hasDivider role="tablist">
        <Tab value="details" label="Details" panelId="bill-details" />
        {poOn && <Tab value="purchase-orders" label={poTabLabel} panelId="bill-purchase-orders" />}
        <Tab value="activity" label="Activity" panelId="bill-activity" />
        <Tab value="vendor" label="Vendor" panelId="bill-vendor" />
      </TabList>

      {tab === 'details' && (
        <div role="tabpanel" id="bill-details">
          <VStack gap={5}>
            {!poOn && siteAction}
            <MetadataList>
              <MetadataListItem label="Invoice date">{date(b.invoice_date)}</MetadataListItem>
              <MetadataListItem label="Due">
                {b.due_date ? (
                  <>
                    {date(b.due_date)} {isOpen && <DueText iso={b.due_date} />}
                  </>
                ) : (
                  'Not set'
                )}
              </MetadataListItem>
              {b.memo && <MetadataListItem label="Memo">{b.memo}</MetadataListItem>}
              {(detail.dispute || !!detail.credited_cents) && (
                <>
                  <MetadataListItem label="Invoiced">{moneyIn(detail.invoiced_cents ?? b.amount_cents, b.currency)}</MetadataListItem>
                  {!!detail.credited_cents && <MetadataListItem label="Credited">{moneyIn(detail.credited_cents, b.currency)}</MetadataListItem>}
                  {!!detail.disputed_cents && <MetadataListItem label="Withheld">{moneyIn(detail.disputed_cents, b.currency)}</MetadataListItem>}
                  <MetadataListItem label="Payable">{moneyIn(detail.payable_cents ?? b.amount_cents, b.currency)}</MetadataListItem>
                </>
              )}
              {detail.card_on_file?.card && (
                <MetadataListItem label="Card on file">
                  ••{detail.card_on_file.card.last_four}
                  {detail.card_on_file.card.nickname ? ` · ${detail.card_on_file.card.nickname}` : ''}
                  {detail.card_on_file.card.funding && <Text type="supporting" display="block">{cardFunding[detail.card_on_file.card.funding].name}</Text>}
                </MetadataListItem>
              )}
              {detail.card_funding && b.state === 'open' && <MetadataListItem label="Card funding">
                {detail.card_funding.state === 'applied' ? `Funded · waiting for the charge since ${date(detail.card_funding.created_at)}` : 'Waiting for the bank to confirm the card limit'}
              </MetadataListItem>}
              {!!detail.card_on_file?.ambiguous_cards.length && (
                <MetadataListItem label="Card on file">
                  Several cards could pay this bill (
                  {detail.card_on_file.ambiguous_cards.map((c) => `••${c.last_four}`).join(', ')}); a person decides
                </MetadataListItem>
              )}
              {detail.card_charge && (
                <MetadataListItem label="Card charge">
                  <VStack gap={1}>
                    <Text>
                      ••{detail.card_charge.last_four} · {money(detail.card_charge.amount_cents)} on {date(detail.card_charge.charged_at)}
                      {detail.card_charge.rule === 'set'
                        ? ' (matched as a set)'
                        : detail.card_charge.rule === 'amount'
                          ? ' (matched by amount)'
                          : ''}
                      {detail.card_charge.link && (
                        <>
                          {' '}· <Link href={detail.card_charge.link}>In Mercury</Link>
                        </>
                      )}
                    </Text>
                    {detail.card_charge.bills.length > 1 && (
                      <Text type="supporting">
                        Paid together with{' '}
                        {detail.card_charge.bills
                          .filter((cb) => cb.bill_id !== b.id)
                          .map((cb, i, arr) => (
                            <span key={cb.bill_id}>
                              <Link href={`/bills/${cb.bill_id}`}>{cb.invoice_number}</Link>
                              {i < arr.length - 1 ? ', ' : ''}
                            </span>
                          ))}
                      </Text>
                    )}
                    {detail.card_charge.receipt_document_id && (
                      <Text type="supporting">
                        Receipt:{' '}
                        <Link href={`/inbox/${detail.card_charge.receipt_document_id}`}>
                          {detail.card_charge.receipt_filename ?? 'View receipt'}
                        </Link>
                      </Text>
                    )}
                  </VStack>
                </MetadataListItem>
              )}
              <MetadataListItem label="Entered by">{b.created_by}</MetadataListItem>
            </MetadataList>

            <CustomDetailsCard
              entity="bill"
              fields={detail.custom_fields ?? []}
              defs={customDefs}
              canEdit={can('bill.update') && b.state !== 'void'}
              onSave={async (custom) => {
                await run('bill.update', { bill_id: b.id, custom });
                toast({ body: 'Details saved' });
                load();
              }}
            />

            {poNeedsPerson && (
              <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                <Text type="supporting">
                  {po.uncovered_cents > 0
                    ? `${money(po.uncovered_cents)} uncovered by purchase orders.`
                    : hasUnpermittedException
                      ? 'A purchase order exception needs review.'
                      : 'A purchase order match suggestion is waiting.'}
                </Text>
                <div style={{ flex: '0 0 auto' }}>
                  <Button
                    label="Review purchase orders"
                    variant="secondary"
                    size="sm"
                    onClick={() => selectTab('purchase-orders')}
                  />
                </div>
              </HStack>
            )}

            {read && <ReadFields read={read} focus={focus} onFocus={setFocus} />}

            {steps.length > 0 && (
              <VStack gap={2}>
                <Heading level={2}>Workflow</Heading>
                <ol className="payvy-steps">
                  {steps.map((s) => (
                    <li key={s.id}>
                      <span className={`payvy-dot payvy-dot-${s.state}`} aria-hidden="true" />
                      <Text>
                        {s.describe}{' '}
                        <Text type="supporting">
                          · {STEP_STATE[s.state].label}
                          {s.at ? ` · ${date(s.at)}` : ''}
                          {s.reason
                            ? ` · ${s.reason}`
                            : s.state === 'active' &&
                                status === 'waiting_until' &&
                                typeof p === 'object' &&
                                typeof p?.reason === 'string'
                              ? ` · ${p.reason}`
                              : ''}
                        </Text>
                      </Text>
                    </li>
                  ))}
                </ol>
              </VStack>
            )}

            {detail.invoice_review && <Card><VStack gap={2}>
              <Text weight="semibold">Invoice review · revision {detail.invoice_review.version}</Text>
              <Text type="supporting">Recorded by {detail.invoice_review.created_by}. Review history and excluded rows remain with the source document.</Text>
              {detail.invoice_review.summary_reason && <Banner status="warning" title="Summary-only bill" description={detail.invoice_review.summary_reason} />}
              {detail.invoice_review.payload.rows.filter(row => row.details && row.excluded_reason === null).map(row => <VStack key={row.id} gap={1}><Text>{row.description} · {row.amount}</Text><Text type="supporting">{Object.entries(row.details ?? {}).filter(([,v]) => typeof v === 'string').map(([k,v]) => `${k.replaceAll('_',' ')}: ${v}`).join(' · ')}</Text>{row.source_resolution && <Text type="supporting">Source check: {row.source_resolution}</Text>}{row.quantity_resolution && <Text type="supporting">Quantity check: {row.quantity_resolution}</Text>}</VStack>)}
              <Link href={`/inbox/${detail.invoice_review.document_id}`}>View source and review history</Link>
            </VStack></Card>}

            {detail.lines.length > 0 && (
              <VStack gap={2}>
                <Heading level={2}>Lines</Heading>
                <BillLines lines={detail.lines} currency={b.currency} />
              </VStack>
            )}

            <SupportingDocuments key={b.id} billId={b.id} closed={b.state === 'void' || b.state === 'rejected'} documents={detail.supporting_documents} changed={load} />
            {!doc && <Text type="supporting">No invoice is attached: this bill was entered without one.</Text>}
          </VStack>
        </div>
      )}

      {tab === 'purchase-orders' && poOn && (
        <div role="tabpanel" id="bill-purchase-orders">
          <VStack gap={3}>
            {siteAction}
            <PoPanel
              key={b.id}
              billId={b.id}
              po={po}
              invoiceText={viewerText && viewerText.documentId === doc?.id ? viewerText.text : ''}
              copiedText={copiedText}
              onClearCopied={() => setCopiedText(null)}
              onRegisterCopyTarget={(fn) => {
                onCopyRef.current = fn;
              }}
              onChange={load}
            />
          </VStack>
        </div>
      )}

      {tab === 'vendor' && (
        <div role="tabpanel" id="bill-vendor">
          <VendorMessages key={b.id} billId={b.id} documents={detail.documents} onChanged={() => void load()} />
        </div>
      )}

      {tab === 'activity' && (
        <div role="tabpanel" id="bill-activity">
          <VStack gap={5}>
            <BillActivity key={b.id} billId={b.id} history={detail.history} />
            {detail.payments.length > 0 && (
              <VStack gap={2}>
                <Heading level={2}>Payments</Heading>
                {detail.group && (
                  <Text type="supporting">
                    Paid together with{' '}
                    {detail.group.bills.filter((g) => g.bill_id !== b.id).map((g, i, arr) => (
                      <span key={g.bill_id}>
                        <Link href={`/bills/${g.bill_id}`}>{g.invoice_number ?? 'another bill'}</Link>
                        {i < arr.length - 1 ? ', ' : ''}
                      </span>
                    ))}{' '}
                    in one payment of {money(detail.group.total_cents)}.
                  </Text>
                )}
                {detail.payments.map((pm) => (
                  <Card key={pm.id}>
                    <HStack hAlign="between" gap={3}>
                      <VStack gap={0}>
                        <Text>
                          {pm.method ? (METHOD[pm.method] ?? pm.method) : 'Paid elsewhere'}
                          {pm.nacha_batch_id && (
                            <> · <Link href={`/nacha-batches/${pm.nacha_batch_id}`}>NACHA batch</Link></>
                          )}
                        </Text>
                        <Text type="supporting">{date(pm.created_at)}</Text>
                      </VStack>
                      <VStack gap={0} hAlign="end">
                        <Text hasTabularNumbers>{money(pm.amount_cents)}</Text>
                        <Badge label={pm.status === 'exported' ? 'Exported (NACHA)' : pm.status.replaceAll('_', ' ')} />
                      </VStack>
                    </HStack>
                    {!pm.nacha_batch_id && ['failed', 'cancelled', 'rejected'].includes(pm.status) && (pm.request_id || pm.transaction_id) && (
                      <Allowed command="payment.recheck">
                        <Button label="Check again with the bank" variant="ghost" size="sm" clickAction={() => recheckPayment(pm.id)} />
                      </Allowed>
                    )}
                  </Card>
                ))}
              </VStack>
            )}

            {detail.arrivals.length > 1 && (
              <VStack gap={2}>
                <Heading level={2}>Received {detail.received_count} times</Heading>
                <Text type="supporting">Every copy of this invoice the vendor sent, oldest first. Only the bill's current amount can be paid.</Text>
                {detail.arrivals.map((a, i) => (
                  <HStack key={a.id} hAlign="between" gap={3}>
                    <VStack gap={0}>
                      <Text>
                        {i === 0 ? 'First received' : `Copy ${i + 1}`} · {money(a.amount_cents)}
                        {a.document_id && <> · <Link href={`/inbox/${a.document_id}`}>Document</Link></>}
                      </Text>
                      <Text type="supporting">
                        {date(a.received_at)} · by {a.received_by}
                        {a.decision === 'pending' && ' · Revised — awaiting a decision'}
                        {a.decision === 'accepted' && ` · Accepted${a.decided_by ? ` by ${a.decided_by}` : ''} — this is the payable amount`}
                        {a.decision === 'rejected' && ` · Rejected${a.decided_by ? ` by ${a.decided_by}` : ''} — the bill kept its amount`}
                        {a.decision === 'superseded' && ' · Superseded by a newer copy'}
                        {a.decision === 'none' && i > 0 && ' · Same amount — a resend'}
                      </Text>
                    </VStack>
                  </HStack>
                ))}
              </VStack>
            )}
          </VStack>
        </div>
      )}
    </VStack>
  );

  return (
    <>
      {doc ? (
        <div className="payvy-split">
          <div className="payvy-split-side">{side}</div>
          <div className="payvy-split-doc">
            <DocumentViewer
              key={doc.id}
              documentId={doc.id}
              contentType={doc.content_type}
              highlights={highlights}
              focus={focus}
              sources={detail.arrangement?.sources}
              arrangement={detail.arrangement?.pages}
              copy={{
                onText: rememberText,
                onCopy: (text) => {
                  // Usable outside the app too, as on invoice review.
                  toSystemClipboard(text.trim());
                  if (onCopyRef.current) {
                    onCopyRef.current(text);
                  } else {
                    setCopiedText(text);
                  }
                },
              }}
            />
          </div>
        </div>
      ) : (
        <div className="payvy-page payvy-page-narrow">{side}</div>
      )}

      {open === 'dispute' && (
        <DisputeDialog billId={b.id} invoiced={detail.invoiced_cents ?? b.amount_cents}
          payableNow={detail.payable_cents ?? b.amount_cents} documents={detail.documents}
          onClose={() => setOpen(null)} onDone={() => { setOpen(null); void load(); }} />
      )}
      {(open === 'apply' || params.has('applyCredit')) && can('credit.apply') && detail.vendor_unapplied_credit_cents != null && (
        <ApplyCredit key={b.id} billId={b.id} vendorId={b.vendor_id} payable={detail.payable_cents ?? b.amount_cents}
          suggested={detail.suggested_credits} creditedDispute={detail.dispute?.outcome === 'credited'}
          onClose={closeApply} onDone={() => { closeApply(); void load(true); }} />
      )}
      {open === 'release' && (
        <ReleaseDialog
          bill={b}
          onClose={() => setOpen(null)}
          onReleased={(message) => {
            toast({ body: message });
            setOpen(null);
            load();
          }}
        />
      )}
      {open === 'reject' && (
        <ReasonDialog
          title={`Reject ${b.vendor_name} ${b.invoice_number}`}
          actionLabel="Reject"
          isRequired
          onClose={() => setOpen(null)}
          onSubmit={async (reason) => {
            await run('bill.reject', { bill_id: b.id, reason });
            toast({ body: 'Rejected' });
            setOpen(null);
            load();
          }}
        />
      )}
    </>
  );
}

/** A PO's period as printed dates: both ends (omitting a repeated year), one end, or nothing. */
interface LineRow extends BillLine, Record<string, unknown> {
  n: number;
}

/** The bill's lines as a table: the description wraps as printed, the numbers stay on one line. */
function BillLines({ lines, currency }: { lines: BillLine[]; currency: string | null | undefined }) {
  const rows: LineRow[] = lines.map((l, i) => ({ ...l, n: i + 1 }));
  const hasQty = lines.some((l) => l.quantity != null && l.quantity !== '');
  const hasRate = lines.some((l) => l.unit_price_cents != null);
  const total = lines.reduce((sum, l) => sum + l.amount_cents, 0);
  const columns: TableColumn<LineRow>[] = [
    { key: 'n', header: '#', width: pixel(36), renderCell: (l) => <span className="payvy-nums">{l.n}</span> },
    {
      key: 'description',
      header: 'Description',
      width: proportional(1, { minWidth: 100 }),
      renderCell: (l) => (
        <div className="payvy-bill-lines-desc">
          <Text>{l.description}</Text>
          {l.account && <Text type="supporting" display="block">Account: {l.account}</Text>}
        </div>
      ),
    },
    ...(hasQty
      ? [{
          key: 'quantity',
          header: 'Qty',
          width: pixel(68),
          align: 'end',
          renderCell: (l) => <span className="payvy-nums">{l.quantity == null || l.quantity === '' ? '' : `${l.quantity}${l.unit ? ` ${l.unit}` : ''}`}</span>,
        } satisfies TableColumn<LineRow>]
      : []),
    ...(hasRate
      ? [{
          key: 'unit_price',
          header: 'Unit price',
          width: pixel(96),
          align: 'end',
          renderCell: (l) => <span className="payvy-nums">{l.unit_price_cents == null ? '' : moneyIn(l.unit_price_cents, currency)}</span>,
        } satisfies TableColumn<LineRow>]
      : []),
    { key: 'amount', header: 'Amount', width: pixel(104), align: 'end', renderCell: (l) => <span className="payvy-nums">{moneyIn(l.amount_cents, currency)}</span> },
  ];
  return (
    <div className="payvy-bill-lines">
      <Table density="compact" verticalAlign="top" columns={columns} data={rows} idKey="n" />
      <div className="payvy-bill-lines-total">
        <Text type="supporting">{lines.length === 1 ? '1 line' : `${lines.length} lines`} · Total</Text>
        <Text weight="semibold" hasTabularNumbers>{moneyIn(total, currency)}</Text>
      </div>
    </div>
  );
}

function periodText(start?: string | null, end?: string | null): string | null {
  if (start && end) {
    if (start === end) return date(start);
    if (start.length === 10 && end.length === 10 && start.slice(0, 4) === end.slice(0, 4)) {
      const s = new Date(`${start}T00:00:00`).toLocaleDateString('en-US', { month: 'short', day: 'numeric' });
      return `${s} – ${date(end)}`;
    }
    return `${date(start)} – ${date(end)}`;
  }
  if (start) return `from ${date(start)}`;
  if (end) return `until ${date(end)}`;
  return null;
}

type EvidenceField = 'po_reference' | 'service_address' | 'vendor_reference';
type EvidenceChecks = Record<EvidenceField, boolean>;
type EvidenceFits = Record<EvidenceField, 'matches' | 'teaches' | 'differs'>;
const evidenceLabels = {po_reference: 'PO number', service_address: 'Service address', vendor_reference: 'Vendor reference'};
type EvidenceOutcome = {field: EvidenceField; status: 'saved' | 'refused'; reason?: 'not_in_document' | 'differs' | 'already_saved'};
function tagOutcome(outcome: EvidenceOutcome) {
  const field = evidenceLabels[outcome.field];
  if (outcome.status === 'saved') return `${field} saved.`;
  if (outcome.reason === 'already_saved') return `${field} was already saved.`;
  if (outcome.reason === 'not_in_document') return `${field} wasn't saved because the invoice text doesn't contain that value.`;
  return `${field} wasn't saved because it differs from the purchase order.`;
}

interface PoLocation {
  service_address?: string | null;
  period_start?: string | null;
  period_end?: string | null;
}
interface PoCandidate extends PoLocation {
  po_id: string;
  po_number: string;
  vendor_reference?: string | null;
  available_cents: number;
  proposed_cents: number;
  over_period: boolean;
  quantity_findings: { kind: string; detail: string }[];
  same_site: boolean;
  same_address: boolean;
  same_reference: boolean;
  in_period: boolean;
  address_conflict: boolean;
  reference_conflict: boolean;
  printed: EvidenceChecks;
  can_teach_reference: boolean;
  matches_warning_reference: boolean;
}
interface PoPreview {
  candidates: PoCandidate[];
  invoice_address: string | null;
  invoice_reference: string | null;
}
const fitsInvoice = (c: PoCandidate) => c.in_period && (c.same_site || c.same_address || c.same_reference);

function diagnosisMessage(d: NonNullable<Detail['purchase_orders']['diagnosis']>): string {
  const why = matchReason(d);
  if (!d.site) return why;
  const considered = d.site.pos.map(p => p.po_number).join(', ') || 'none';
  return `${why} Site ${d.site.name}. Purchase orders considered here: ${considered}.`;
}
function matchReason(d: NonNullable<Detail['purchase_orders']['diagnosis']>): string {
  const n = d.candidate_count ?? 0;
  const openPos = n === 1 ? '1 open purchase order' : `${n} open purchase orders`;
  switch (d.reason) {
    case 'no_hints':
      return `No PO number or service address was read from this invoice. This vendor has ${openPos}.`;
    case 'po_number_names_none':
      return "The PO number read from this invoice doesn't match any active purchase order for this vendor.";
    case 'address_names_none':
      return "The service address read from this invoice doesn't match any active purchase order for this vendor.";
    case 'several_candidates':
      return `Several active purchase orders match this invoice (${n} candidates).`;
    case 'not_in_period':
      return `${d.po_number ? `PO ${d.po_number}` : 'The matching PO'} doesn't cover this invoice's date.`;
    case 'not_covered':
      return `${d.po_number ? `PO ${d.po_number}` : 'The matching PO'} doesn't have enough unbilled amount to cover this bill.`;
    case 'outside_lead':
      return `${d.po_number ? `PO ${d.po_number}` : 'The nearest PO'} starts nearest this invoice's date, but the bill is dated more than 14 days before its period.`;
    case 'nearest_tie':
      return `POs ${d.po_number ?? ''} and ${d.other_po_number ?? ''} start equally near this invoice's date; a person decides.`;
    case 'nearest_no_room':
      return `${d.po_number ? `PO ${d.po_number}` : 'The nearest PO'} is the period this bill belongs to but has only ${money(d.unbilled_cents ?? 0)} unbilled; a person decides.`;
    case 'purchase_orders_off':
      return 'Purchase orders are turned off for this company.';
    case 'no_active_po':
      return 'This vendor has no active purchase orders.';
    default:
      return "This bill didn't automatically match a purchase order.";
  }
}

/** Keep long PO numbers on one line without hiding the distinguishing suffix. */
function shortPoNumber(poNumber: string): string {
  if (poNumber.length <= 26) return poNumber;
  return `${poNumber.slice(0, 14)}…${poNumber.slice(-10)}`;
}

function OrderLocation({ order }: { order: PoLocation }) {
  const period = periodText(order.period_start, order.period_end);
  return <span className="payvy-po-row-primary payvy-po-location">
    {order.service_address ?? 'No service address'}
    {period && <><br />{period}</>}
  </span>;
}

function capitalize(s: string): string {
  return s ? s[0]!.toUpperCase() + s.slice(1) : s;
}

function exceptionTitle(kind: string, overridden: boolean): string {
  switch (kind) {
    case 'no_po':
      return overridden ? 'Permitted without a purchase order' : 'Needs a purchase order';
    case 'uncovered':
      return overridden ? 'Uncovered amount permitted' : "Bill isn't covered in full";
    case 'over_available':
      return overridden ? 'Excess over PO amount permitted' : 'Exceeds available PO amount';
    case 'over_period':
      return overridden ? 'Out-of-period invoice permitted' : 'Invoice date is outside the PO period';
    case 'suspended_po':
      return overridden ? 'Suspended PO permitted' : 'Matched purchase order is suspended';
    case 'ineligible_po':
      return overridden ? 'Inactive PO permitted' : 'Matched purchase order is no longer active';
    case 'funding_not_verified':
      return overridden ? 'Missing funding signal permitted' : "Customer funding isn't recorded yet";
    case 'quantity_over':
      return overridden ? 'Excess quantity permitted' : 'Billed quantity exceeds what was ordered';
    case 'rate_mismatch':
      return overridden ? 'Rate difference permitted' : "Unit rate doesn't match the purchase order";
    default:
      return overridden ? 'Purchase order exception permitted' : 'Purchase order exception blocks payment';
  }
}

function exceptionDetail(e: { kind: string; excess_cents: number; detail: string }): string {
  // The server's shortfall detail begins with raw cents; display it as currency.
  if ((e.kind === 'uncovered' || e.kind === 'over_available') && /^\d+\s+of this bill/.test(e.detail)) {
    return e.detail.replace(/^\d+/, money(e.excess_cents));
  }
  return capitalize(e.detail);
}

function noticeTitle(kind: string, poNumber?: string | null): string {
  switch (kind) {
    case 'over_period':
      return poNumber ? `Outside PO ${shortPoNumber(poNumber)}'s period` : 'Outside PO period';
    case 'quantity_over':
      return poNumber ? `Quantity exceeds PO ${shortPoNumber(poNumber)}` : 'Billed quantity exceeds order';
    case 'rate_mismatch':
      return poNumber ? `Unit rate differs from PO ${shortPoNumber(poNumber)}` : 'Unit rate differs from PO';
    case 'unmatched_line':
      return poNumber ? `Line didn't match PO ${shortPoNumber(poNumber)}` : "Invoice line didn't match a PO line";
    case 'ambiguous_line':
      return poNumber ? `Line matches several lines on PO ${shortPoNumber(poNumber)}` : 'Invoice line matches more than one PO line';
    default:
      return poNumber ? `Note on PO ${shortPoNumber(poNumber)}` : 'Purchase order note';
  }
}

function allocationStateBadge(state: string): { label: string; variant: 'info' | 'success' | 'neutral' } {
  switch (state) {
    case 'reserved':
      return { label: 'Reserved', variant: 'info' };
    case 'accepted':
      return { label: 'Accepted', variant: 'success' };
    case 'consumed':
      return { label: 'Consumed', variant: 'success' };
    case 'released':
      return { label: 'Released', variant: 'neutral' };
    default:
      return { label: capitalize(state), variant: 'neutral' };
  }
}

/** PO matching beside the invoice: identify, reserve, accept, override.
 * Matching prepares the bill; it never approves or pays it. */
function PoPanel({ billId, po, invoiceText, copiedText, onClearCopied, onRegisterCopyTarget, onChange }: {
  billId: string;
  po: Detail['purchase_orders'];
  invoiceText: string;
  copiedText: string | null;
  onClearCopied: () => void;
  onRegisterCopyTarget: (fn: ((text: string) => void) | null) => void;
  onChange: () => Promise<void>;
}) {
  const [preview, setPreview] = useState<PoPreview | null>(null);
  const [previewError, setPreviewError] = useState('');
  const [amounts, setAmounts] = useState<Record<string, string>>({});
  const [customAmounts, setCustomAmounts] = useState<Set<string>>(() => new Set());
  const [showAllCandidates, setShowAllCandidates] = useState(false);
  const [showOverride, setShowOverride] = useState(false);
  const [excess, setExcess] = useState('');
  const [reason, setReason] = useState('');
  const [reverseId, setReverseId] = useState<string | null>(null);
  const [taggingPo, setTaggingPo] = useState<PoCandidate | null>(null);
  const [evidence, setEvidence] = useState<Record<EvidenceField, string>>({
    po_reference: '',
    service_address: '',
    vendor_reference: '',
  });
  const [validation, setValidation] = useState<{po: PoCandidate; values: typeof evidence; matches: EvidenceFits} | null>(null);
  const [tagError, setTagError] = useState('');
  const [confirming, setConfirming] = useState(false);
  const [alternateAmount, setAlternateAmount] = useState('');
  const [warning, setWarning] = useState<{
    printed: string; chosen: PoCandidate; other: PoCandidate; requested?: number; reserve: () => Promise<void>; useOther: (amount?: number) => Promise<void>;
  } | null>(null);
  const validated = validation?.values === evidence && validation.po === taggingPo ? validation.matches : null;
  const latestOrder = preview?.candidates.find(c => c.po_id === taggingPo?.po_id) ?? taggingPo;
  const showExample = taggingPo && latestOrder && (latestOrder.can_teach_reference || Object.values(latestOrder.printed).some(Boolean));
  const alternateCents = toCents(alternateAmount);
  const needsAmount = warning?.requested !== undefined && warning.requested > warning.other.available_cents;
  const validAmount = warning && alternateCents !== null && alternateCents > 0 && alternateCents <= warning.other.available_cents;
  useEffect(() => {
    if (!taggingPo || !Object.values(evidence).some(v => v.trim())) return;
    let live = true;
    const timer = setTimeout(() => {
      run<{matches: EvidenceFits}>('po.match_evidence', {po_id: taggingPo.po_id, ...evidence})
        .then(({result}) => { if (live) setValidation({po: taggingPo, values: evidence, matches: result.matches}); })
        .catch(e => { if (live) setTagError(e.message); });
    }, 150);
    return () => { live = false; clearTimeout(timer); };
  }, [taggingPo, evidence]);
  const [activeField, setActiveField] = useState<EvidenceField>('service_address');
  const [retrying, setRetrying] = useState(false);
  const [suggestionBusy, setSuggestionBusy] = useState(false);
  const [choosingOther, setChoosingOther] = useState(false);
  const toast = useToast();

  useEffect(() => {
    if (!showExample) {
      onRegisterCopyTarget(null);
      return;
    }
    onRegisterCopyTarget((text: string) => {
      setEvidence((prev) => ({ ...prev, [activeField]: text }));
    });
    return () => onRegisterCopyTarget(null);
  }, [showExample, activeField, onRegisterCopyTarget]);

  // A grounded suggestion already supplies printed text while the PDF loads
  // or if it cannot open. Use the same candidate comparison in either case.
  const previewText = invoiceText || po.suggestion?.evidence.locations
    ?.filter(location => location.grounded)
    .map(location => location.quote)
    .join('\n');
  const previewRequest = useRef(0);
  const loadPreview = useCallback(async () => {
    const request = ++previewRequest.current;
    setPreviewError('');
    try {
      const { result } = await run<PoPreview>('po.match_preview', {
        bill_id: billId,
        ...(previewText && { invoice_text: previewText }),
      });
      if (request !== previewRequest.current) return;
      setPreview(result);
      const next: Record<string, string> = {};
      for (const c of result.candidates) {
        if (c.proposed_cents > 0) next[c.po_id] = dollars(c.proposed_cents);
      }
      setAmounts(next);
      setCustomAmounts(new Set());
    } catch (error) {
      if (request === previewRequest.current) {
        setPreview(null);
        setPreviewError(error instanceof Error ? error.message : String(error));
      }
    }
  }, [billId, previewText]);
  useEffect(() => {
    void loadPreview();
    return () => { previewRequest.current++; };
  }, [loadPreview, po.uncovered_cents]);

  async function refreshMatch() {
    await Promise.all([onChange(), loadPreview()]);
  }

  async function showMatchError(error: unknown) {
    await refreshMatch();
    toast({ body: error instanceof Error ? error.message : String(error), type: 'error' });
  }

  // The override form permits the first exception still standing.
  const firstUnpermitted = po.exceptions.find((e) => !e.overridden);
  useEffect(() => {
    if (firstUnpermitted) {
      setExcess(dollars(firstUnpermitted.excess_cents));
    } else {
      setShowOverride(false);
    }
  }, [firstUnpermitted?.kind, firstUnpermitted?.excess_cents]); // eslint-disable-line react-hooks/exhaustive-deps

  async function retryMatch() {
    setRetrying(true);
    try {
      const r = await run<{ matched: { po_number: string } | null; diagnosis: NonNullable<Detail['purchase_orders']['diagnosis']> }>('po.match_retry', { bill_id: billId });
      if (r.result.matched) {
        toast({ body: `Matched to ${r.result.matched.po_number}` });
      } else {
        toast({ body: diagnosisMessage(r.result.diagnosis) });
      }
      await refreshMatch();
    } catch (e) {
      await showMatchError(e);
    } finally {
      setRetrying(false);
    }
  }

  async function applyAllocations(allocations: PoMatchApplyInput['allocations'], example?: PoCandidate) {
    closeTag();
    try {
      const input: PoMatchApplyInput = { bill_id: billId, allocations };
      const p = await previewCommand('po.match_apply', input);
      await run('po.match_apply', input, p.confirm_token);
      toast({ body: allocations.length === 1 ? 'Reserved against the purchase order' :
        `Reserved ${money(allocations.reduce((sum, a) => sum + a.amount_cents, 0))} against ${allocations.length} purchase orders` });
      if (example) {
        setTaggingPo(example);
        if (copiedText) setEvidence(prev => ({ ...prev, service_address: copiedText }));
      }
      await refreshMatch();
    } catch (e) {
      await showMatchError(e);
    }
  }

  function disagreement(c: PoCandidate) {
    for (const other of sortedCandidates) {
      if (c.address_conflict && other.same_address && preview?.invoice_address)
        return {printed: preview.invoice_address, chosen: c, other};
      if (c.reference_conflict && other.matches_warning_reference && preview?.invoice_reference)
        return {printed: preview.invoice_reference, chosen: c, other};
    }
    return null;
  }

  async function reserve(allocations: PoMatchApplyInput['allocations'], reviewed = new Set<string>()) {
    for (const a of allocations) {
      if (reviewed.has(a.po_id)) continue;
      const candidate = candidateById(a.po_id);
      const conflict = candidate && disagreement(candidate);
      if (conflict) {
        closeTag();
        const other = conflict.other;
        const rest = allocations.filter(x => x.po_id !== a.po_id && x.po_id !== other.po_id);
        const moved = a.amount_cents + (allocations.find(x => x.po_id === other.po_id)?.amount_cents ?? 0);
        setAlternateAmount(dollars(Math.min(moved, other.available_cents)));
        setWarning({
          ...conflict, requested: moved,
          reserve: () => reserve(allocations, new Set([...reviewed, a.po_id])),
          useOther: (amount = moved) => reserve(
            [{po_id: other.po_id, amount_cents: amount}, ...rest], new Set([...reviewed, other.po_id]),
          ),
        });
        return;
      }
    }
    await applyAllocations(allocations, allocations.length === 1 ? candidateById(allocations[0].po_id) : undefined);
  }

  async function confirmReservation(action: () => Promise<void>) {
    setConfirming(true);
    setWarning(null);
    try {
      await action();
    } finally {
      setConfirming(false);
    }
  }

  async function reserveOne(c: PoCandidate) {
    const amount = toCents(amounts[c.po_id] ?? '');
    if (amount !== null && amount > 0) await reserve([{po_id: c.po_id, amount_cents: amount}]);
  }

  async function saveTag() {
    if (!validated || !taggingPo) return;
    const tags = (Object.keys(evidence) as EvidenceField[])
      .filter(field => validated[field] !== 'differs' && evidence[field].trim())
      .map(field => ({field, quote: evidence[field].trim()}));
    const [first, ...rest] = tags;
    if (!first) return;
    try {
      const {result} = await run<{outcomes: EvidenceOutcome[]}>('po.match_tag', {bill_id: billId, po_id: taggingPo.po_id, evidence: [first, ...rest]});
      const partial = result.outcomes.some(o => o.status === 'refused');
      if (partial) {
        setTagError(result.outcomes.map(tagOutcome).join(' '));
        setEvidence(prev => {
          const next = {...prev};
          for (const o of result.outcomes) if (o.status === 'saved') next[o.field] = '';
          return next;
        });
      } else {
        toast({body: 'Saved matching example for this vendor'});
        closeTag();
      }
      await onChange();
    } catch (e) {
      setTagError(e instanceof ApiError && e.code === 'reference_not_printed'
        ? tagOutcome({field:'vendor_reference',status:'refused',reason:'not_in_document'})
        : e instanceof Error ? e.message : String(e));
    }
  }

  function closeTag() {
    setTaggingPo(null);
    setActiveField('service_address');
    setEvidence({ po_reference: '', service_address: '', vendor_reference: '' });
    setTagError('');
    setValidation(null);
    onClearCopied();
  }

  async function accept(allocationId: string) {
    try {
      await run('po.allocation_accept', { allocation_id: allocationId });
      onChange();
    } catch (e) {
      await showMatchError(e);
    }
  }

  async function override() {
    const amount = toCents(excess);
    if (amount === null || !reason.trim()) return;
    try {
      // Confirmed: permit exactly the excess the preview checked.
      const input = { bill_id: billId, authorized_excess_cents: amount, reason: reason.trim() };
      const p = await previewCommand('po.override', input);
      await run('po.override', input, p.confirm_token);
      toast({ body: 'Exception permitted for this bill' });
      setReason('');
      setShowOverride(false);
      onChange();
    } catch (e) {
      await showMatchError(e);
    }
  }

  async function acceptSuggestion(suggestionId: string) {
    setSuggestionBusy(true);
    try {
      const input = { suggestion_id: suggestionId };
      const p = await previewCommand('po.suggestion_accept', input);
      await run('po.suggestion_accept', input, p.confirm_token);
      toast({ body: 'Accepted PO suggestion and reserved bill' });
      setChoosingOther(false);
      await refreshMatch();
    } catch (e) {
      await showMatchError(e);
    } finally {
      setSuggestionBusy(false);
    }
  }

  async function rejectSuggestion(suggestionId: string, chosenPoId?: string) {
    setSuggestionBusy(true);
    try {
      const input = {
        suggestion_id: suggestionId,
        ...(chosenPoId ? { chosen_po_id: chosenPoId } : {}),
      };
      const p = await previewCommand('po.suggestion_reject', input);
      await run('po.suggestion_reject', input, p.confirm_token);
      toast({ body: chosenPoId ? 'Reserved against chosen purchase order' : 'Dismissed PO suggestion' });
      setChoosingOther(false);
      await refreshMatch();
    } catch (e) {
      await showMatchError(e);
    } finally {
      setSuggestionBusy(false);
    }
  }

  async function chooseSuggestion(suggestion: PoSuggestion, poId: string) {
    const choose = (id: string) => id === suggestion.po_id
      ? acceptSuggestion(suggestion.id)
      : rejectSuggestion(suggestion.id, id);
    const candidate = candidateById(poId);
    const conflict = candidate && disagreement(candidate);
    if (conflict) {
      closeTag();
      const other = conflict.other;
      setAlternateAmount(dollars(Math.min(po.uncovered_cents, other.available_cents)));
      setWarning({
        ...conflict, requested: po.uncovered_cents, reserve: () => choose(poId),
        // Suggestion decisions reserve the whole bill. A chosen partial amount
        // uses the usual hand reservation, which also closes the suggestion.
        useOther: amount => amount === undefined
          ? choose(other.po_id)
          : applyAllocations([{po_id: other.po_id, amount_cents: amount}], other),
      });
      return;
    }
    await choose(poId);
  }

  const allCandidates = preview?.candidates ?? [];
  // Once the bill is covered, or a PO has nothing left, there is nothing to
  // reserve against it: only POs with room are offered.
  const sortedCandidates = useMemo(() => {
    if (po.uncovered_cents <= 0) return [];
    const available = allCandidates
      .filter((c) => c.available_cents > 0)
      .map((c, idx) => ({ c, idx }));
    available.sort((a, b) => {
      if (fitsInvoice(a.c) !== fitsInvoice(b.c)) return fitsInvoice(a.c) ? -1 : 1;
      if (a.c.over_period !== b.c.over_period) return a.c.over_period ? 1 : -1;
      const aStart = a.c.period_start ?? '';
      const bStart = b.c.period_start ?? '';
      if (aStart !== bStart) {
        if (!aStart) return 1;
        if (!bStart) return -1;
        return aStart.localeCompare(bStart);
      }
      return a.idx - b.idx;
    });
    return available.map((x) => x.c);
  }, [allCandidates, po.uncovered_cents]);

  const visibleCandidates = showAllCandidates ? sortedCandidates : sortedCandidates.slice(0, Math.max(5, sortedCandidates.filter(fitsInvoice).length));
  const hiddenCandidatesCount = sortedCandidates.length - visibleCandidates.length;

  const candidateById = (id: string) => allCandidates.find((x) => x.po_id === id);

  const primaryQuoteOf = (s: PoSuggestion | null | undefined) => {
    const locs = s?.evidence?.locations ?? [];
    // The quote that names the suggested PO, not merely the first one found.
    const names = (l: (typeof locs)[number]) => l.grounded && (l.status === 'verified' || l.status === 'unverified');
    return locs.find((l) => names(l) && l.matched_po_number === s?.po_number)
      ?? locs.find(names)
      ?? locs.find((l) => l.grounded);
  };
  const unverifiedReasonText = (r: string | null) => {
    switch (r) {
      case 'not_in_period':
        return "This PO's service period does not cover the invoice date.";
      case 'not_covered':
        return "This PO's unbilled amount does not cover the whole bill.";
      case 'outside_lead':
        return 'The bill is dated more than 14 days before this period starts.';
      case 'nearest_no_room':
        return 'The nearest period has no room for the whole bill.';
      case 'several_candidates':
        return 'More than one active PO fits this invoice.';
      case 'conflicting_locations':
        return 'Quotes on the invoice point to different POs.';
      case 'printed_po_differs':
        return 'The invoice prints a PO number that names a different PO.';
      case 'address_differs':
        return "The PO number printed is for another job's address.";
      default:
        return r ? r.replaceAll('_', ' ') : 'Needs a person to confirm.';
    }
  };

  // Every filled amount at once, when there is more than one and together
  // they fit what the bill still has uncovered.
  const filled = sortedCandidates
    .map((c) => ({ po_id: c.po_id, amount_cents: toCents(amounts[c.po_id] ?? '') }))
    .filter((x): x is { po_id: string; amount_cents: number } => x.amount_cents !== null && x.amount_cents > 0);
  const filledTotal = filled.reduce((sum, x) => sum + x.amount_cents, 0);
  const [firstFilled, ...restFilled] = filled;
  const reserveAll = firstFilled && restFilled.length > 0 && filledTotal <= po.uncovered_cents
    ? { allocations: [firstFilled, ...restFilled] as PoMatchApplyInput['allocations'], total: filledTotal }
    : null;
  const openSuggestion = po.suggestion && po.suggestion.po_id ? po.suggestion : null;
  const openQuote = primaryQuoteOf(openSuggestion);
  const appliedQuote = primaryQuoteOf(po.applied_suggestion);
  const otherCandidates = openSuggestion
    ? sortedCandidates.filter((c) => c.po_id !== openSuggestion.po_id)
    : [];

  // Deduplicate banners so each distinct problem appears at most once.
  const uniqueExceptions = useMemo(() => {
    const seen = new Set<string>();
    const out: typeof po.exceptions = [];
    for (const e of po.exceptions) {
      if (seen.has(e.kind)) continue;
      seen.add(e.kind);
      out.push(e);
    }
    return out;
  }, [po.exceptions]);
  const exceptionKinds = new Set(uniqueExceptions.map((e) => e.kind));

  const uniqueNotices = useMemo(() => {
    const seen = new Set<string>();
    const out: typeof po.notices = [];
    for (const n of po.notices) {
      if (exceptionKinds.has(n.kind)) continue;
      const key = `${n.kind}:${n.po_number ?? ''}`;
      if (seen.has(key)) continue;
      seen.add(key);
      out.push(n);
    }
    return out;
  }, [po.notices, exceptionKinds]);
  const noticeKeys = new Set(uniqueNotices.map((n) => `${n.kind}:${n.po_number ?? ''}`));

  const extraQuantityFindings = useMemo(() => {
    if (po.policy.quantity_matching !== 'enforce') return [];
    const seen = new Set<string>();
    return po.quantity_findings.filter((f) => {
      if (po.exception && (f.kind === 'quantity_over' || f.kind === 'rate_mismatch')) return false;
      const key = `${f.kind}:${f.po_number}`;
      if (noticeKeys.has(key) || seen.has(key)) return false;
      seen.add(key);
      return true;
    });
  }, [po.policy.quantity_matching, po.quantity_findings, po.exception, noticeKeys]);

  const multiPoQuantities = new Set(po.quantity_lines.map((q) => q.po_number)).size > 1;
  const firstUnpermittedKind = firstUnpermitted?.kind ?? null;

  const coverageState: { label: string; variant: 'success' | 'warning' | 'neutral'; figures: string } =
    po.uncovered_cents <= 0 && po.covered_cents > 0
      ? { label: 'Covered in full', variant: 'success', figures: money(po.covered_cents) }
      : po.covered_cents > 0 && po.uncovered_cents > 0
        ? { label: 'Partly covered', variant: 'warning', figures: `${money(po.covered_cents)} covered · ${money(po.uncovered_cents)} uncovered` }
        : po.uncovered_cents > 0
          ? { label: 'Not matched', variant: po.exception && !po.overridden ? 'warning' : 'neutral', figures: `${money(po.uncovered_cents)} uncovered` }
          : { label: 'Nothing to cover', variant: 'neutral', figures: money(0) };

  return (
    <VStack gap={4}>
      {previewError && <div role="alert">
        <Banner status="error" title="Couldn’t load the purchase order preview" description={previewError} />
        <Button label="Retry" size="sm" clickAction={loadPreview} />
      </div>}
      {/* 1. Is this bill covered? */}
      <section className="payvy-po-section" aria-label="Coverage">
        <div className="payvy-po-status">
          <span className="payvy-po-status-main">
            <Badge label={coverageState.label} variant={coverageState.variant} />
          </span>
          <span className="payvy-po-status-figures">{coverageState.figures}</span>
        </div>

        {po.applied_suggestion && (
          <Banner
            status="info"
            title={`Matched automatically to PO ${shortPoNumber(po.applied_suggestion.po_number ?? '')}`}
            description={
              appliedQuote
                ? `Reserved automatically because the invoice prints '${appliedQuote.quote}' (page ${appliedQuote.page}).`
                : 'Reserved automatically from a verified quote on the invoice.'
            }
          />
        )}

        {openSuggestion && (
          <section aria-label="PO match suggestion">
            <Card>
              <VStack gap={2}>
                <HStack gap={2} vAlign="center" wrap="wrap">
                  <Text weight="semibold">
                    Suggested: PO {openSuggestion.po_number}
                    {openQuote ? `, because the invoice prints '${openQuote.quote}'` : ''}
                  </Text>
                  {!openSuggestion.verified && (
                    <Badge label="Unverified" variant="warning" />
                  )}
                </HStack>
                {!openSuggestion.verified && (
                  <Text type="supporting">{unverifiedReasonText(openSuggestion.reason)}</Text>
                )}
                <HStack gap={2} wrap="wrap">
                  <Allowed command="po.suggestion_accept">
                    <Button
                      label="Accept"
                      variant="primary"
                      size="sm"
                      isDisabled={suggestionBusy || !preview}
                      clickAction={() => chooseSuggestion(openSuggestion, openSuggestion.po_id!)}
                    />
                  </Allowed>
                  <Allowed command="po.suggestion_reject">
                    {otherCandidates.length > 0 && (
                      <Button
                        label="Choose another…"
                        variant="secondary"
                        size="sm"
                        isDisabled={suggestionBusy}
                        onClick={() => setChoosingOther((v) => !v)}
                      />
                    )}
                    <Button
                      label="None of these"
                      variant="ghost"
                      size="sm"
                      isDisabled={suggestionBusy}
                      clickAction={() => void rejectSuggestion(openSuggestion.id)}
                    />
                  </Allowed>
                </HStack>
                {choosingOther && otherCandidates.length > 0 && (
                  <div className="payvy-po-list">
                    {otherCandidates.map((c) => (
                      <div key={c.po_id} className="payvy-po-row">
                        <div className="payvy-po-row-top">
                          <OrderLocation order={c} />
                          <span className="payvy-po-row-amount">{money(c.available_cents)}<span>left</span></span>
                        </div>
                        <div className="payvy-po-row-sub"><span title={c.po_number}>{shortPoNumber(c.po_number)}</span></div>
                        <div className="payvy-po-row-actions">
                          <Button
                            label={`Choose ${c.po_number}`}
                            variant="secondary"
                            size="sm"
                            isDisabled={suggestionBusy}
                            clickAction={() => chooseSuggestion(openSuggestion, c.po_id)}
                          />
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </VStack>
            </Card>
          </section>
        )}

        {po.diagnosis && po.diagnosis.outcome === 'not_matched' && (
          <Banner
            status="info"
            title="Not matched automatically"
            description={
              po.matching_note
                ? `${diagnosisMessage(po.diagnosis)} ${po.matching_note}`
                : diagnosisMessage(po.diagnosis)
            }
            endContent={
              <Allowed command="po.match_retry">
                <Button label="Try again" variant="secondary" size="sm" isDisabled={retrying} clickAction={retryMatch} />
              </Allowed>
            }
          />
        )}

        {uniqueExceptions.map((e) => {
          const isFirstUnpermitted = !e.overridden && e.kind === firstUnpermittedKind;
          const cannotPermitNote = isFirstUnpermitted && !po.can_override
            ? " An admin who didn't prepare this bill can permit this exception."
            : '';
          if (e.overridden) {
            return (
              <Banner
                key={e.kind}
                status="info"
                title={exceptionTitle(e.kind, true)}
                description={`${exceptionDetail(e)}${e.overridden_by ? ` Permitted by ${e.overridden_by}, who can't release this bill.` : ''}`}
              />
            );
          }
          return (
            <Banner
              key={e.kind}
              status="warning"
              title={exceptionTitle(e.kind, false)}
              description={`${exceptionDetail(e)}${cannotPermitNote}`}
              endContent={
                isFirstUnpermitted && po.can_override ? (
                  <Button
                    label={showOverride ? 'Cancel' : 'Permit excess'}
                    variant="secondary"
                    size="sm"
                    onClick={() => setShowOverride((v) => !v)}
                  />
                ) : undefined
              }
              collapsible={false}
            >
              {isFirstUnpermitted && po.can_override && showOverride ? (
                <VStack gap={2}>
                  <TextInput label="Permit excess ($)" value={excess} onChange={setExcess} />
                  <TextInput label="Reason (required)" value={reason} onChange={setReason} />
                  <HStack gap={2}>
                    <Button label="Permit this exception" variant="primary" size="sm" onClick={override} isDisabled={!reason.trim()} />
                  </HStack>
                  <Text type="supporting">
                    Permitting is bound to this bill, its POs and this excess. It does not add PO capacity.
                  </Text>
                </VStack>
              ) : undefined}
            </Banner>
          );
        })}

        {po.funding_withdrawn && (
          <Banner
            status="warning"
            title="Customer funding withdrawn after this bill was released"
            description={po.funding_withdrawn.reason
              ? `Reason: ${po.funding_withdrawn.reason}. Nothing is reversed; this is on the record.`
              : 'Nothing is reversed; this is on the record.'}
          />
        )}

        {po.exceptions.some((e) => e.kind === 'funding_not_verified') && po.allocations.filter((a) => !a.po_funded).length > 0 && (
          <Banner
            status="info"
            title="Customer funding is recorded on the purchase order"
            description="Payment waits until every purchase order this bill is matched to is funded, or a customer_funded signal is recorded on the bill."
            endContent={
              <HStack gap={2}>
                {po.allocations.filter((a) => !a.po_funded).map((a) => (
                  <Button key={a.allocation_id} label={a.po_number ?? 'Purchase order'} variant="ghost" size="sm" href="/purchase-orders" />
                ))}
              </HStack>
            }
          />
        )}

        {uniqueNotices.map((n, i) => (
          <Banner
            key={`${n.kind}-${n.po_number ?? i}`}
            status="info"
            title={noticeTitle(n.kind, n.po_number)}
            description={capitalize(n.detail)}
          />
        ))}

        {extraQuantityFindings.map((f, i) => (
          <Banner
            key={`${f.kind}-${f.po_number}-${i}`}
            status={f.kind === 'quantity_over' || f.kind === 'rate_mismatch' ? 'warning' : 'info'}
            title={noticeTitle(f.kind, f.po_number)}
            description={capitalize(f.detail)}
          />
        ))}
      </section>

      {/* 2. What it is matched to (allocations) */}
      {po.allocations.length > 0 && (
        <section className="payvy-po-section" aria-label="Matched purchase orders">
          <div className="payvy-po-section-head">
            <h3>Matched</h3>
          </div>
          <div className="payvy-po-list">
            {po.allocations.map((a) => {
              const badge = allocationStateBadge(a.state);
              const poLabel = a.po_number ?? 'PO';
              return (
                <div key={a.allocation_id} className="payvy-po-row">
                  <div className="payvy-po-row-top">
                    <OrderLocation order={a} />
                    <span className="payvy-po-row-amount">{money(a.amount_cents)}</span>
                  </div>
                  <div className="payvy-po-row-sub">
                    <Badge label={badge.label} variant={badge.variant} />
                    {a.po_funding_state === 'funded' && <Badge label="Funded" variant="success" />}
                    {a.po_funding_state === 'held' && <Badge label="Held" variant="info" />}
                    {a.po_funding_state === 'partial' && <Badge label="Part funded" variant="warning" />}
                    {!a.po_funding_state && a.po_funded && <Badge label="Funded" variant="success" />}
                    <span className="payvy-po-number" title={poLabel}>{shortPoNumber(poLabel)}</span>
                  </div>
                  <div className="payvy-po-row-actions">
                    <HStack gap={2}>
                      {a.state === 'reserved' && <Button label="Accept" variant="secondary" size="sm" clickAction={() => accept(a.allocation_id)} />}
                      <Button label="Reverse…" variant="ghost" size="sm" onClick={() => setReverseId(a.allocation_id)} />
                    </HStack>
                  </div>
                </div>
              );
            })}
          </div>
        </section>
      )}

      {warning && (
        <Dialog isOpen onOpenChange={open => !open && !confirming && setWarning(null)} purpose="form">
          <DialogHeader title="Check the purchase order" />
          <VStack padding={3} gap={3}>
            <Text>This invoice prints {warning.printed}, which matches {warning.other.po_number} ({periodText(warning.other.period_start, warning.other.period_end) ?? 'no period specified'}). You selected {warning.chosen.po_number}.</Text>
            {needsAmount && <>
              <Text>{warning.other.po_number} has {money(warning.other.available_cents)} available for the {money(warning.requested!)} requested. Choose the total to reserve on this order.</Text>
              <TextInput label={`Amount for ${warning.other.po_number}`} value={alternateAmount} onChange={setAlternateAmount} />
              {validAmount &&
                <Text type="supporting">{money(warning.requested! - alternateCents)} of the requested amount will stay uncovered.</Text>}
            </>}
            <HStack gap={2} wrap="wrap">
              <Button label="Reserve here anyway" variant="secondary" isDisabled={confirming} clickAction={() => confirmReservation(warning.reserve)} />
              <Button label={`Use ${warning.other.po_number}`} isDisabled={confirming || (needsAmount && !validAmount)}
                clickAction={() => confirmReservation(() => warning.useOther(needsAmount ? alternateCents! : undefined))} />
            </HStack>
          </VStack>
        </Dialog>
      )}
      {tagError && <Banner status="error" title={tagError} />}
      {showExample && (
        <Card>
          <VStack gap={2}>
            <Text type="supporting">Click or enter invoice text to save a matching example for this vendor.</Text>
            {([
              ['po_reference', 'number'],
              ['service_address', 'address'],
              ['vendor_reference', 'reference'],
            ] as const).map(([field, noun]) => (
              <div key={field} onFocusCapture={() => setActiveField(field)}>
                <TextInput label={evidenceLabels[field]} value={evidence[field]}
                  onChange={v => { setTagError(''); setEvidence(prev => ({...prev, [field]: v})); }} />
                {evidence[field].trim() && validated && (
                  <Text type="supporting">{validated[field] === 'matches' ? <span role="img" aria-label="Matches">✓</span> : validated[field] === 'teaches' ? "Will be saved as this site's reference" : `Doesn't match this order's ${noun}`}</Text>
                )}
              </div>
            ))}
            <HStack gap={2}>
              <Allowed command="po.match_tag">
                <Button label="Save example" size="sm" isDisabled={!Object.values(validated ?? {}).some(fit => fit === 'matches' || fit === 'teaches')} clickAction={saveTag} />
              </Allowed>
              <Button label="Skip" variant="ghost" size="sm" onClick={closeTag} />
            </HStack>
          </VStack>
        </Card>
      )}

      {po.quantity_lines.length > 0 && (
        <section className="payvy-po-section" aria-label="Quantities">
          <div className="payvy-po-section-head">
            <h3>Quantities</h3>
          </div>
          <div className="payvy-table">
            <table className="payvy-po-qty-table">
              <thead>
                <tr>
                  <th>Description</th>
                  <th className="payvy-num">Billed</th>
                  <th className="payvy-num">Left</th>
                  <th className="payvy-num">Rate</th>
                </tr>
              </thead>
              <tbody>
                {po.quantity_lines.map((q, i) => (
                  <tr key={i}>
                    <td>
                      {q.description}
                      {multiPoQuantities && <span className="payvy-po-qty-sub">{shortPoNumber(q.po_number)}</span>}
                    </td>
                    <td className="payvy-num">
                      {q.billed} of {q.ordered}
                      {q.unit ? ` ${q.unit}` : ''}
                    </td>
                    <td className="payvy-num">{q.remaining}</td>
                    <td className="payvy-num">{q.unit_price_cents != null ? money(q.unit_price_cents) : '—'}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
      )}

      {/* 3. What it could be matched to (candidates) */}
      {sortedCandidates.length > 0 && (
        <section className="payvy-po-section" aria-label="Available purchase orders">
          <div className="payvy-po-section-head">
            <h3>Available purchase orders</h3>
            {sortedCandidates.length > 1 && <span className="payvy-po-status-figures">{sortedCandidates.length}</span>}
          </div>
          <div className="payvy-po-list">
            {visibleCandidates.map((c, index) => {
              const canCoverWhole = c.available_cents >= po.uncovered_cents;
              const editingAmount = customAmounts.has(c.po_id) || !canCoverWhole;
              const reserveCents = toCents(amounts[c.po_id] ?? '') ?? Math.min(c.available_cents, po.uncovered_cents);
              return (
                <Fragment key={c.po_id}>
                  {!fitsInvoice(c) && (index === 0 || fitsInvoice(visibleCandidates[index - 1]!)) && <h4>Other purchase orders</h4>}
                  <div className="payvy-po-row">
                    <div className="payvy-po-row-top">
                      <OrderLocation order={c} />
                      <span className="payvy-po-row-amount">{money(c.available_cents)}<span>left</span></span>
                    </div>
                    <div className="payvy-po-row-sub">
                      <span className="payvy-po-number" title={c.po_number}>{shortPoNumber(c.po_number)}</span>
                      {c.same_address && <Badge label="Same address" variant="neutral" />}
                      {c.same_reference && <Badge label="Same reference" variant="neutral" />}
                      {c.same_site && !c.same_address && !c.same_reference && <Badge label="Same site" variant="neutral" />}
                      {c.in_period && <Badge label="In period" variant="neutral" />}
                      {c.over_period && <Badge label="Outside its period" variant="warning" />}
                      {c.quantity_findings.length > 0 && (
                        <Badge
                          label={`${c.quantity_findings.length} quantity ${c.quantity_findings.length === 1 ? 'finding' : 'findings'}`}
                          variant="warning"
                        />
                      )}
                      {c.vendor_reference && <span>Ref {c.vendor_reference}</span>}
                    </div>
                    <div className="payvy-po-row-actions">
                      {editingAmount ? (
                        <div className="payvy-po-amount-edit">
                          <TextInput
                            label={`Amount for ${c.po_number}`}
                            isLabelHidden
                            value={amounts[c.po_id] ?? ''}
                            onChange={(v: string) => setAmounts((m) => ({ ...m, [c.po_id]: v }))}
                          />
                          <Button
                            label="Reserve"
                            aria-label={`Reserve against ${c.po_number}`}
                            variant="secondary"
                            size="sm"
                            clickAction={() => reserveOne(c)}
                          />
                        </div>
                      ) : (
                        <>
                          <Button
                            label={`Reserve ${money(reserveCents)}`}
                            aria-label={`Reserve against ${c.po_number}`}
                            variant="secondary"
                            size="sm"
                            clickAction={() => reserveOne(c)}
                          />
                          <Button
                            label="Change amount"
                            variant="ghost"
                            size="sm"
                            onClick={() => setCustomAmounts((s) => new Set(s).add(c.po_id))}
                          />
                        </>
                      )}
                    </div>
                  </div>
                </Fragment>
              );
            })}
          </div>
          {hiddenCandidatesCount > 0 && (
            <div>
              <Button
                label={`Show ${hiddenCandidatesCount} more`}
                variant="ghost"
                size="sm"
                onClick={() => setShowAllCandidates(true)}
              />
            </div>
          )}
          {reserveAll && (
            <HStack hAlign="end">
              <Button label={`Reserve all · ${money(reserveAll.total)}`} variant="primary" size="sm" clickAction={() => reserve(reserveAll.allocations)} />
            </HStack>
          )}
        </section>
      )}

      {sortedCandidates.length === 0 && po.allocations.length === 0 && !po.exception && (
        <Text type="supporting">No active purchase order for this vendor.</Text>
      )}

      {reverseId && (
        <ReasonDialog
          title="Reverse this allocation"
          actionLabel="Reverse"
          isRequired
          onClose={() => setReverseId(null)}
          onSubmit={async (r) => {
            try {
              await run('po.allocation_reverse', { allocation_id: reverseId, reason: r });
              setReverseId(null);
            } finally {
              await refreshMatch();
            }
          }}
        />
      )}
    </VStack>
  );
}
