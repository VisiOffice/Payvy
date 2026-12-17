// A vendor that keeps one of the company's cards and charges it: which card,
// and the charges Payvy has seen on it. Linking, matching and dismissing are
// a person's (vendor.link_card, card.match_charge, card.dismiss_charge).
import type { ComponentProps } from 'react';
import { useRef, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { DropdownMenu } from '@astryxdesign/core/DropdownMenu';
import { Table, pixel, proportional, type TableColumn } from '@astryxdesign/core/Table';
import { DateInput } from '@astryxdesign/core/DateInput';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { MultiSelector, type MultiSelectorHandle } from '@astryxdesign/core/MultiSelector';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { preview, run } from '../api/client';
import { RemittanceChoice } from '../notifications/RemittanceChoice';
import type { Listed } from '../bills/BillsTable';
import { date, money } from '../money';
import { cardFunding, type FundingMode } from '../cards/funding';
import { IssueCard, type CardBankOption } from '../cards/IssueCard';
import { Allowed, useCan } from '../permissions';

type CardScope = 'general' | 'pos' | 'sites';
const scopeOptions = [
  { value: 'general', label: 'Any bill (the general card)', description: 'Takes every bill no other card claims.' },
  { value: 'pos', label: 'Specific purchase orders' },
  { value: 'sites', label: 'Specific sites' },
];

export interface CardOnFile extends Record<string, unknown> {
  id: string;
  connection_id?: string;
  provider?: string;
  provider_name?: string;
  limit_interval?: string;
  last_four: string;
  nickname: string | null;
  kind: string;
  charges_from: string;
  general: boolean;
  funding?: FundingMode;
  last_limit_cents?: number | null;
  limit_pending?: boolean;
  limit_state?: string;
  target?: {waiting_cents:number; offset_window_cents:number; expired_unresolved_cents:number; limit_cents:number; chargeable_cents:number} | null;
  limit_error?: string;
  last_drift?: {at:string; payload:{observed:{amountCents:number}; previous_target_cents:number}};
  last_mismatch?: {at:string; payload:{expected_remaining_cents:number; observed_remaining_cents:number; limit_cents:number}};
  linked_by: string;
  linked_at: string;
  site_ids?: string[];
  sites?: { id: string; name: string }[];
  pos: { po_id: string; po_number: string; service_address: string | null }[];
}

const intervalLabel = (interval?: string) => (interval === 'all_time' ? 'all-time' : interval ?? 'yearly');

interface VendorPo { id: string; street_key: string | null; po_number: string; service_address: string | null; status: string }

export interface CardChargeBill {
  bill_id: string;
  invoice_number: string;
  bill_state: string;
  amount_cents: number;
}

export interface CardCharge {
  id: string;
  transaction_id: string;
  amount_cents: number;
  status: 'pending' | 'posted' | 'reversed';
  counterparty: string | null;
  charged_at: string;
  bill_id: string | null;
  invoice_number: string | null;
  bill_state: string | null;
  bills?: CardChargeBill[];
  rule: string | null;
  dismissed_reason: string | null;
  link: string | null;
  receipt_document_id?: string | null;
  receipt_filename?: string | null;
  needs?: string | null;
}

interface BankCard {
  id: string;
  last_four: string;
  nickname: string | null;
  kind: string;
  status: string;
  on_file_with?: { vendor_id: string; vendor_name: string | null };
}

type ISODate = NonNullable<ComponentProps<typeof DateInput>['value']>;
const message = (e: unknown) => (e instanceof Error ? e.message : String(e));
const label = (c: { last_four: string; nickname: string | null; kind: string }) =>
  `••${c.last_four}${c.nickname ? ` · ${c.nickname}` : ''} · ${c.kind}`;

type FundingCard = Pick<CardOnFile, 'id' | 'last_four' | 'funding'>;
interface Limit { amountCents: number; interval: string }
interface FundingPreview {
  before: Limit;
  after: Limit;
  released_bill_count?: number | null;
  released_waiting_cents?: number | null;
  chargeable_cents?: number | null;
}
interface FundingReview extends FundingPreview {
  card: FundingCard;
  mode: FundingMode;
  token?: string;
  newlyLinked: boolean;
}

/** The released bills behind the figure, when the vendor's bills on screen
 *  add up to exactly what the server counted for this card. Otherwise none:
 *  a vendor with several cards could show another card's bills here. */
type BillRow = { id: string; invoice: string; dated: string; amount: number };
function releasedBills(review: FundingReview, bills: Listed[] | null): BillRow[] {
  if (!bills || !review.released_bill_count || review.released_waiting_cents == null) return [];
  const waiting = bills.filter((b) => b.released_to_card && (b.progress as { status?: string } | null)?.status === 'released');
  const total = waiting.reduce((sum, b) => sum + b.payable_cents, 0);
  if (waiting.length !== review.released_bill_count || total !== review.released_waiting_cents) return [];
  return waiting.map((b) => ({
    id: b.bill.id,
    invoice: b.bill.invoice_number ?? 'No number',
    dated: b.bill.invoice_date ? date(b.bill.invoice_date) : '',
    amount: b.payable_cents,
  }));
}

const billColumns: TableColumn<BillRow>[] = [
  { key: 'invoice', header: 'Invoice', width: proportional(2, { minWidth: 0 }), renderCell: (b) => <Link href={`/bills/${b.id}`}>{b.invoice}</Link> },
  { key: 'dated', header: 'Dated', width: proportional(2, { minWidth: 0 }), renderCell: (b) => b.dated },
  { key: 'amount', header: 'Amount', width: pixel(110), align: 'end', renderCell: (b) => money(b.amount) },
];

/** What the change does, in as few words as it takes: who sets the limit,
 *  what it is right now, and what moves it. */
function FundingSummary({ review, vendor, bills }: { review: FundingReview; vendor: string; bills: Listed[] | null }) {
  const atBank = `${money(review.before.amountCents)} ${intervalLabel(review.before.interval)}`;
  if (review.mode === 'open') {
    return (
      <VStack gap={3}>
        <Text>Payvy will stop changing this card's limit. Releasing a bill won't make room on the card: you set the limit at the bank.</Text>
        <MetadataList>
          <MetadataListItem label="Limit at the bank">{atBank}, left as it is</MetadataListItem>
        </MetadataList>
      </VStack>
    );
  }
  const count = review.released_bill_count;
  const chargeable = review.chargeable_cents ?? review.released_waiting_cents;
  const rows = chargeable != null && chargeable > 0 && chargeable === review.released_waiting_cents ? releasedBills(review, bills) : [];
  // An older server sends no count; the figure itself still says what it will be.
  const chip = count == null ? null
    : count === 0 ? 'Nothing released yet'
    : !chargeable ? 'Already charged'
    : count === 1 ? '1 released bill' : `${count} released bills`;
  const isAllTime = review.after.interval === 'all_time';
  const bankAfter = `${money(review.after.amountCents)} ${intervalLabel(review.after.interval)}`;
  return (
    <VStack gap={3}>
      <Text>{vendor} will be able to charge this card only for bills you've released.</Text>
      <VStack gap={1}>
        <Text type="supporting">{vendor} will be able to charge</Text>
        <HStack gap={2} vAlign="center" wrap="wrap">
          <Text size="xl" weight="semibold">{money(chargeable ?? review.after.amountCents)}</Text>
          {chip && <Badge label={chip} variant={chargeable ? 'info' : 'neutral'} />}
        </HStack>
      </VStack>
      {rows.length > 0 && <Table density="compact" columns={billColumns} data={rows} idKey="id" />}
      <Text type="supporting">
        Releasing a bill adds its amount. When {vendor} charges it, that amount is used up and doesn't come back.
      </Text>
      <Text type="supporting">
        At the bank today: {atBank}. Limit after this change: {bankAfter}.{' '}
        {isAllTime
          ? `It can read higher than what ${vendor} can charge, because the bank counts lifetime net spend against an all-time limit.`
          : `It can read higher than what ${vendor} can charge, because the bank counts a year of charges against it.`}
      </Text>
    </VStack>
  );
}

export function VendorCardOnFile({
  vendorId,
  vendorName,
  cardBanks = [],
  cardsOnFile,
  pendingIssue,
  pendingIssueBank,
  charges,
  bills,
  onChanged,
}: {
  vendorId: string;
  vendorName: string;
  cardBanks?: CardBankOption[];
  cardsOnFile: CardOnFile[];
  pendingIssue?: string | null;
  pendingIssueBank?: { connection_id: string; provider: string; provider_name: string } | null;
  charges: CardCharge[];
  bills: Listed[] | null;
  onChanged: () => Promise<void>;
}) {
  const [showAll, setShowAll] = useState(false);
  const [fundingReview, setFundingReview] = useState<FundingReview | null>(null);

  async function reviewFunding(card: FundingCard, newlyLinked = false) {
    const mode = card.funding === 'per_bill' ? 'open' : 'per_bill';
    setError(null);
    setBusy(true);
    try {
      // Only the return to the bank is confirmed, so only it carries a token.
      const p = await preview<FundingPreview>('vendor.card_set_funding', { vendor_card_id: card.id, funding: mode });
      setShowAll(false);
      setFundingReview({ ...p.result, card, mode, token: p.confirm_token, newlyLinked });
    } catch (e) {
      if (!newlyLinked) { setShowAll(false); setError(message(e)); }
    } finally {
      setBusy(false);
    }
  }
  const [scope, setScope] = useState<CardScope>();
  const [limits, setLimits] = useState<string | null>(null);
  const can = useCan();
  const [linkPos, setLinkPos] = useState<string[]>([]);
  const [vendorPos, setVendorPos] = useState<VendorPo[] | null>(null);
  const [editing, setEditing] = useState<string | null>(null);
  const [editScope, setEditScope] = useState<CardScope>('general');
  const [siteOptions, setSiteOptions] = useState<{ value: string; label: string }[]>([]);
  const [linkSites, setLinkSites] = useState<string[]>([]);
  const [editSites, setEditSites] = useState<string[]>([]);
  const [editPos, setEditPos] = useState<string[]>([]);
  const [choosing, setChoosing] = useState(false);
  const [linkConnectionId, setLinkConnectionId] = useState<string | undefined>();
  const [cards, setCards] = useState<BankCard[] | null>(null);
  const [chosen, setChosen] = useState<string | undefined>();
  const [from, setFrom] = useState<string>('');
  const [removing, setRemoving] = useState<string | null>(null);
  const [reason, setReason] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function act(f: () => Promise<unknown>, onCommitted?: () => void) {
    setBusy(true);
    setError(null);
    try {
      await f();
      onCommitted?.();
      await onChanged();
      return true;
    } catch (e) {
      setError(message(e));
      return false;
    } finally {
      setBusy(false);
    }
  }

  async function loadScopes() {
    const [orders, locations] = await Promise.all([
      run<{ purchase_orders: VendorPo[] }>('po.list', { vendor_id: vendorId }),
      run<{ sites: { id: string; name: string; retired_at: string | null }[] }>('site.list', { vendor_id: vendorId }),
    ]);
    const live = locations.result.sites.filter(s => !s.retired_at);
    const pos = orders.result.purchase_orders;
    setVendorPos(pos);
    setSiteOptions(live.map(s => ({ value: s.id, label: s.name })));
    const addresses = pos.filter(po => po.status === 'active').map(po => po.street_key ?? po.service_address?.trim()).filter(Boolean);
    return live.length > 0 || new Set(addresses).size > 1;
  }

  async function loadBankCards(conn?: string) {
    setCards(null);
    setChosen(undefined);
    setError(null);
    const r = await run<{ connection_id: string; cards: BankCard[] }>(
      'bank.cards',
      conn ? { connection_id: conn } : {},
    );
    setLinkConnectionId(r.result.connection_id ?? conn);
    setCards(r.result.cards);
  }

  async function openChooser() {
    setScope(undefined);
    setCards(null);
    setLinkPos([]);
    setLinkSites([]);
    setChoosing(true);
    setChosen(undefined);
    setError(null);
    const initialConn = pendingIssueBank?.connection_id ?? cardBanks[0]?.connection_id;
    setLinkConnectionId(initialConn);
    try {
      const [r, requiresChoice] = await Promise.all([
        run<{ connection_id: string; cards: BankCard[] }>(
          'bank.cards',
          initialConn ? { connection_id: initialConn } : {},
        ),
        pendingIssue ? Promise.resolve(false) : loadScopes(),
      ]);
      setLinkConnectionId(r.result.connection_id ?? initialConn);
      setScope(requiresChoice ? undefined : 'general');
      setCards(r.result.cards);
    } catch (e) {
      setError(message(e));
    }
  }

  const usable = (cards ?? []).filter(
    (c) => ['active', 'frozen'].includes(c.status) && !c.on_file_with,
  );

  const editingCard = cardsOnFile.find(card => card.id === editing);
  const limitCard = cardsOnFile.find(card => card.id === limits);
  const columns: TableColumn<CardOnFile>[] = [
    { key: 'card', header: 'Card', width: proportional(2, { minWidth: 0 }), renderCell: k => [`••${k.last_four}`, k.nickname].filter(Boolean).join(' · ') },
    { key: 'scope', header: 'For', width: proportional(2, { minWidth: 0 }), renderCell: k =>
      k.general ? 'General' : k.sites?.length ? k.sites.map(s => s.name).join(', ') :
        <details>
          <summary>{k.pos.length} {k.pos.length === 1 ? 'purchase order' : 'purchase orders'}</summary>
          <ul>{k.pos.map(po => <li key={po.po_id}>{[po.po_number, po.service_address].filter(Boolean).join(' · ')}</li>)}</ul>
        </details> },
    { key: 'funding', header: 'Funding', width: proportional(3, { minWidth: 0 }), renderCell: k => (
      <VStack gap={1}>
        <VStack gap={0}>
          <Text>{cardFunding[k.funding ?? 'open'].name}</Text>
          <Text type="supporting">{cardFunding[k.funding ?? 'open'].description}</Text>
          {k.limit_error && <Text type="supporting">{k.limit_error}</Text>}
          {k.limit_pending && <Text type="supporting">Update pending</Text>}
          {k.limit_state === 'failed' && <Text type="supporting">Update refused</Text>}
        </VStack>
        <HStack gap={1} wrap="wrap">
          {k.target && <Button size="sm" variant="secondary" label={k.last_limit_cents == null ? 'Awaiting confirmation' : `${money(k.last_limit_cents)} ${intervalLabel(k.limit_interval)}`}
            onClick={() => { setShowAll(false); setLimits(k.id); }} />}
          {can('vendor.card_set_funding') && <Button label="Change" size="sm" variant="secondary" isDisabled={busy} onClick={() => void reviewFunding(k)} />}
        </HStack>
      </VStack>) },
    { key: 'linked', header: 'Linked', width: proportional(2, { minWidth: 0 }), renderCell: k =>
      <VStack gap={0}><Text>{k.linked_by}</Text><Text type="supporting">{date(k.linked_at)}</Text></VStack> },
    { key: 'charges_from', header: 'Match charges from', width: proportional(2, { minWidth: 0 }),
      renderCell: k => date(k.charges_from) },
    { key: 'actions', header: '', width: pixel(72), renderCell: k => {
      const items = [
        ...(can('vendor.card_set_funding') ? [{label: 'Change funding…', onClick: () => void reviewFunding(k)}] : []),
        ...(can('vendor.card_set_pos') ? [{label: 'Change scope…', onClick: () => {
          setShowAll(false);
          void loadScopes().catch(e => setError(message(e)));
          setEditing(k.id);
          setEditScope(k.general ? 'general' : k.site_ids?.length ? 'sites' : 'pos');
          setEditSites(k.site_ids ?? []);
          setEditPos(k.pos.map(po => po.po_id));
        }}] : []),
        ...(can('vendor.unlink_card') ? [{label: 'Remove card', onClick: () => { setShowAll(false); setRemoving(k.id); setReason(''); }}] : []),
      ];
      return items.length > 0 && <DropdownMenu items={items} hasChevron={false} menuWidth={190}
        button={{label: '•••', 'aria-label': `Actions for card ${k.last_four}`, variant: 'ghost', size: 'sm', isDisabled: busy}} />;
    } },
  ];

  // The panel's columns shrink to fit it. The full table keeps readable widths and scrolls on a phone.
  const fullColumns = columns.map(c => c.key === 'actions' ? c
    : { ...c, width: proportional(c.key === 'funding' ? 3 : 2, { minWidth: c.key === 'funding' ? 180 : 120 }) });

  return (
    <VStack gap={3}>
      <Text type="supporting">{vendorName} charges the card, so releasing a bill sends no transfer and the matching posted charge marks it paid.</Text>
      {pendingIssue && <Banner status="warning" title={`Check the card in ${pendingIssueBank?.provider_name ?? 'Mercury'}`}
        description={`${pendingIssueBank?.provider_name ?? 'Mercury'} did not confirm whether it created the card. Select the issued card to recover its original scope.`} />}
      {!choosing && !removing && (
        <HStack gap={2} wrap="wrap">
          <Allowed command="vendor.issue_card">
            {!pendingIssue && <IssueCard vendorId={vendorId} cardBanks={cardBanks} sites={siteOptions} loadScopes={async () => { await loadScopes(); }} refresh={onChanged}
              pos={(vendorPos ?? []).map(po => ({value:po.id,label:po.po_number}))} />}
          </Allowed>
          <Allowed command="vendor.link_card">
            <Button label={pendingIssue ? "Recover issued card…" : "Link a card…"} variant="secondary" size="sm" isDisabled={busy} onClick={openChooser} />
          </Allowed>
        </HStack>
      )}

      {choosing && (
        <Dialog isOpen onOpenChange={open => { if (!open && !busy) setChoosing(false); }} purpose="form">
          <DialogHeader title={pendingIssue ? 'Recover issued card' : 'Link a card'} />
          <VStack gap={2} padding={3}>
            {error && <Banner status="error" title={error} />}
            {!pendingIssue && cardBanks.length > 1 && (
              <Selector
                label="Bank"
                value={linkConnectionId}
                onChange={(v) => {
                  void loadBankCards(v).catch((e) => setError(message(e)));
                }}
                isDisabled={busy}
                options={cardBanks.map((b) => ({
                  value: b.connection_id,
                  label: `${b.provider_name} · ${b.account_name}`,
                }))}
              />
            )}
            {!cards && error && <Button label="Retry" size="sm" clickAction={openChooser} />}
            {!cards && !error && <Text type="supporting">Asking the bank for your cards…</Text>}
            {cards && usable.length === 0 && <Text>No other active card is free to link. A card can be on file with one vendor only.</Text>}
            {usable.length > 0 && (
              <Selector
                label="Card at the bank"
                placeholder="Choose the card this vendor keeps"
                value={chosen}
                onChange={setChosen}
                isDisabled={busy}
                options={usable.map((c) => ({ value: c.id, label: `${label(c)}${c.status === 'frozen' ? ' · frozen' : ''}` }))}
              />
            )}
            {!pendingIssue && <>
              <Selector
                label="This card is for"
                value={scope}
                isRequired
                isDisabled={!cards}
                placeholder="Choose a scope"
                onChange={(v) => setScope(v as typeof scope)}
                options={scopeOptions}
              />
              {scope === 'sites' && <MultiSelector label="Sites" value={linkSites} onChange={setLinkSites} options={siteOptions} />}
              {scope === 'pos' && (
                <MultiSelector label="Purchase orders" placeholder="Choose purchase orders" value={linkPos} onChange={setLinkPos}
                  options={(vendorPos ?? []).map((po) => ({ value: po.id, label: po.service_address ? `${po.po_number} · ${po.service_address}` : po.po_number }))} />
              )}
              <DateInput
                label="Match charges from"
                format="date"
                value={/^\d{4}-\d{2}-\d{2}$/.test(from) ? (from as ISODate) : undefined}
                onChange={(v) => setFrom(v ?? '')}
              />
              <Text type="supporting">Leave empty to start 30 days back. Earlier charges are left alone.</Text>
            </>}
            <HStack gap={2}>
              <Button
                label={pendingIssue ? "Recover card" : "Link card"}
                isDisabled={busy || !chosen || (!pendingIssue && !scope) || (scope === 'sites' && !linkSites.length) || (scope === 'pos' && linkPos.length === 0)}
                clickAction={async () => {
                  let linked: FundingCard | undefined;
                  const ok = await act(async () => {
                    const response = await run<{ card: FundingCard }>('vendor.link_card', {
                      vendor_id: vendorId, card_id: chosen!,
                      ...(linkConnectionId ? { connection_id: linkConnectionId } : {}),
                      ...(pendingIssue ? {issue_attempt_id:pendingIssue} : from ? { charges_from: from } : {}),
                      ...(scope === 'sites' ? { site_ids: linkSites } : {}),
                      ...(scope === 'pos' ? { po_ids: linkPos as [string, ...string[]] } : {}),
                    });
                    linked = response.result.card;
                  }, () => setChoosing(false));
                  if (ok && linked && !pendingIssue && can('vendor.card_set_funding')) await reviewFunding(linked, true);
                }}
              />
              <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={() => setChoosing(false)} />
            </HStack>
          </VStack>
        </Dialog>
      )}

      {cardsOnFile.length > 0 && <>
        <div className="payvy-table payvy-grid payvy-card-table">
          <Table density="compact" columns={columns.filter(c => c.key !== 'linked' && c.key !== 'charges_from')}
            data={cardsOnFile.slice(-5)} idKey="id" />
        </div>
        <HStack>
          <Button label={cardsOnFile.length > 5 ? `View all ${cardsOnFile.length} cards` : 'View all cards'}
            variant="secondary" size="sm" isDisabled={busy} onClick={() => setShowAll(true)} />
        </HStack>
      </>}
      {showAll && <Dialog isOpen onOpenChange={setShowAll} width={1000} purpose="info">
        <DialogHeader title="All cards on file" onOpenChange={setShowAll} />
        <VStack padding={3}>
          <div className="payvy-table payvy-grid payvy-card-table payvy-card-table-full">
            <Table density="compact" columns={fullColumns} data={cardsOnFile} idKey="id" />
          </div>
        </VStack>
      </Dialog>}
      {limitCard?.target && <Dialog isOpen onOpenChange={open => !open && setLimits(null)} purpose="form">
        <DialogHeader title={`Funding for ••${limitCard.last_four}`} />
        <MetadataList>
          <MetadataListItem label={!limitCard.limit_pending && limitCard.limit_state === 'applied' && limitCard.last_limit_cents === limitCard.target.limit_cents ? 'Vendor can charge now' : 'Vendor can charge once the limit is in place'}>{money(limitCard.target.chargeable_cents)}</MetadataListItem>
          <MetadataListItem label={`Bank limit (${intervalLabel(limitCard.limit_interval)})`}>{limitCard.last_limit_cents == null ? 'Awaiting confirmation' : money(limitCard.last_limit_cents)}{limitCard.limit_pending && ' · update pending'}{limitCard.limit_state === 'failed' && ' · update refused'}</MetadataListItem>
          <MetadataListItem label="Target bank limit">{money(limitCard.target.limit_cents)}</MetadataListItem>
          <MetadataListItem label="Waiting bills">{money(limitCard.target.waiting_cents)}</MetadataListItem>
          {!!limitCard.target.offset_window_cents && <MetadataListItem label={limitCard.limit_interval === 'all_time' ? 'Charges offset (lifetime)' : 'Charges offset in the last year'}>{money(limitCard.target.offset_window_cents)}</MetadataListItem>}
          {!!limitCard.target.expired_unresolved_cents && <MetadataListItem label="Unresolved charges past the yearly window">−{money(limitCard.target.expired_unresolved_cents)}</MetadataListItem>}
          {limitCard.last_drift && <MetadataListItem label="Bank limit differed">{money(limitCard.last_drift.payload.observed.amountCents)} on {date(limitCard.last_drift.at)}</MetadataListItem>}
          {limitCard.last_mismatch && <MetadataListItem label="Remaining room differed">Bank reported {money(limitCard.last_mismatch.payload.observed_remaining_cents)} (expected {money(limitCard.last_mismatch.payload.expected_remaining_cents)}) on {date(limitCard.last_mismatch.at)}</MetadataListItem>}
        </MetadataList>
      </Dialog>}
      {fundingReview && <Dialog isOpen onOpenChange={open => !open && !busy && setFundingReview(null)} purpose="form" width={480}>
        <DialogHeader title={cardFunding[fundingReview.mode].title(fundingReview.card.last_four)} />
        <VStack gap={2} padding={3}>
          <FundingSummary review={fundingReview} vendor={vendorName} bills={bills} />
          {error && <Banner status="error" title={error} />}
          <HStack gap={2} wrap="wrap">
            <Button label={fundingReview.newlyLinked ? "I'll set it at the bank" : 'Cancel'} variant="secondary"
              isDisabled={busy} onClick={() => setFundingReview(null)} />
            <Button label={cardFunding[fundingReview.mode].confirm} isDisabled={busy} clickAction={async () => {
              await act(() => run('vendor.card_set_funding', {
                vendor_card_id: fundingReview.card.id, funding: fundingReview.mode,
              }, fundingReview.token), () => setFundingReview(null));
            }} />
          </HStack>
        </VStack>
      </Dialog>}
      {editingCard && (
        <Dialog isOpen onOpenChange={open => !open && setEditing(null)} purpose="form">
          <DialogHeader title={`Change scope for ••${editingCard.last_four}`} />
          <VStack gap={2} padding={3}>
            <Selector label="This card is for" value={editScope}
              onChange={v => setEditScope(v as CardScope)} options={scopeOptions} />
            {editScope === 'pos' && (
              <MultiSelector label="Purchase orders" placeholder="Choose purchase orders" value={editPos} onChange={setEditPos}
                options={(vendorPos ?? []).map(po => ({value: po.id, label: [po.po_number, po.service_address].filter(Boolean).join(' · ')}))} />
            )}
            {editScope === 'sites' && <MultiSelector label="Sites" value={editSites} onChange={setEditSites} options={siteOptions} />}
            {error && <Banner status="error" title={error} />}
            <HStack gap={2}>
              <Button label="Save scope" isDisabled={busy || (editScope === 'pos' && !editPos.length) || (editScope === 'sites' && !editSites.length)}
                clickAction={async () => {
                  await act(() => editScope === 'sites'
                    ? run('vendor.card_set_sites', { vendor_card_id: editingCard.id, site_ids: editSites })
                    : run('vendor.card_set_pos', { vendor_card_id: editingCard.id, po_ids: editScope === 'general' ? [] : editPos }),
                    () => setEditing(null));
                }} />
              <Button label="Cancel" variant="ghost" onClick={() => setEditing(null)} />
            </HStack>
          </VStack>
        </Dialog>
      )}
      {removing && (
        <Dialog isOpen onOpenChange={open => { if (!open && !busy) setRemoving(null); }} purpose="form">
          <DialogHeader title={`Remove card ••${cardsOnFile.find(k => k.id === removing)?.last_four}`} />
          <VStack gap={2} padding={3}>
            {error && <Banner status="error" title={error} />}
            <TextInput label="Why remove it" value={reason} onChange={setReason} placeholder="e.g. they now take ACH" isDisabled={busy} />
            <HStack gap={2}>
              <Button
                label="Remove card"
                variant="destructive"
                isDisabled={busy || !reason.trim()}
                clickAction={async () => {
                  const ok = await act(() => run('vendor.unlink_card', { vendor_id: vendorId, vendor_card_id: removing, reason: reason.trim() }));
                  if (ok) setRemoving(null);
                }}
              />
              <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={() => setRemoving(null)} />
            </HStack>
          </VStack>
        </Dialog>
      )}

      {error && !choosing && !removing && !editingCard && !fundingReview && <Banner status="error" title={error} />}

      {charges.length > 0 && (() => {
        const matchedBillIds = new Set(
          charges.flatMap((c) => (c.bills?.length ? c.bills.map((b) => b.bill_id) : c.bill_id ? [c.bill_id] : [])),
        );
        return (
          <VStack gap={2}>
            <Text weight="semibold">Charges</Text>
            {charges.map((c) => (
              <Charge
                key={c.id}
                charge={c}
                bills={bills}
                matchedBillIds={matchedBillIds}
                busy={busy}
                act={act}
                vendorId={vendorId}
                vendorName={vendorName}
              />
            ))}
          </VStack>
        );
      })()}
    </VStack>
  );
}

function Charge({
  charge: c,
  bills,
  matchedBillIds,
  busy,
  act,
  vendorId,
  vendorName,
}: {
  charge: CardCharge;
  bills: Listed[] | null;
  matchedBillIds: Set<string>;
  busy: boolean;
  act: (f: () => Promise<unknown>) => Promise<boolean>;
  vendorId: string;
  vendorName: string;
}) {
  const [mode, setMode] = useState<'match' | 'dismiss' | null>(null);
  const [sendRemittance, setSendRemittance] = useState(true);
  const [selectedBills, setSelectedBills] = useState<string[]>([]);
  const [reason, setReason] = useState('');
  const selectorRef = useRef<MultiSelectorHandle>(null);

  const paired: CardChargeBill[] = c.bills?.length
    ? c.bills
    : c.bill_id
      ? [{ bill_id: c.bill_id, invoice_number: c.invoice_number ?? 'a bill', bill_state: c.bill_state ?? 'open', amount_cents: c.amount_cents }]
      : [];
  const candidates = (bills ?? []).filter(
    (b) => b.bill.state === 'open' && !matchedBillIds.has(b.bill.id) && b.payable_cents > 0 && b.payable_cents <= c.amount_cents,
  );
  const selectedTotal = candidates
    .filter((b) => selectedBills.includes(b.bill.id))
    .reduce((sum, b) => sum + b.payable_cents, 0);
  const matchesTotal = selectedBills.length > 0 && selectedTotal === c.amount_cents;
  const open = paired.length === 0 && !c.dismissed_reason && c.status === 'posted' && c.amount_cents > 0;

  return (
    <VStack gap={1}>
      <HStack gap={2} vAlign="center" wrap="wrap">
        <Text>
          {date(c.charged_at)} · {money(c.amount_cents)}
        </Text>
        {c.status === 'pending' && <Badge variant="neutral" label="Pending" />}
        {c.status === 'reversed' && <Badge variant="neutral" label="Reversed" />}
        {c.dismissed_reason && <Badge variant="neutral" label={`Dismissed: ${c.dismissed_reason}`} />}
        {paired.length > 0 && (
          <Text>
            pays{' '}
            {paired.map((b, i) => (
              <span key={b.bill_id}>
                {i > 0 ? ', ' : ''}
                <Link href={`/bills/${b.bill_id}`}>{b.invoice_number || 'a bill'}</Link>
              </span>
            ))}
            {c.rule === 'amount' ? ' (matched by amount)' : c.rule === 'set' ? ' (matched as a set)' : ''}
          </Text>
        )}
        {c.needs && <Badge variant="warning" label="Needs a person" />}
        {c.link && <Link href={c.link}>In Mercury</Link>}
      </HStack>
      {c.receipt_document_id && (
        <HStack gap={2} vAlign="center" wrap="wrap">
          <Text type="supporting">
            Receipt:{' '}
            <Link href={`/inbox/${c.receipt_document_id}`}>{c.receipt_filename ?? 'View receipt'}</Link>
          </Text>
          <Allowed command="card.detach_receipt">
            <Button
              label="Detach receipt"
              variant="ghost"
              size="sm"
              isDisabled={busy}
              clickAction={async () => {
                await act(() => run('card.detach_receipt', { charge_id: c.id, document_id: c.receipt_document_id! }));
              }}
            />
          </Allowed>
        </HStack>
      )}
      {c.needs && <Text type="supporting">{c.needs}</Text>}
      {open && !mode && (
        <HStack gap={2}>
          <Allowed command="card.match_charge">
            <Button
              label="Match to a bill…"
              variant="secondary"
              size="sm"
              isDisabled={busy}
              onClick={() => {
                setSelectedBills([]);
                setMode('match');
              }}
            />
          </Allowed>
          <Allowed command="card.dismiss_charge">
            <Button label="Dismiss…" variant="ghost" size="sm" isDisabled={busy} onClick={() => setMode('dismiss')} />
          </Allowed>
        </HStack>
      )}
      {mode === 'match' && (
        <VStack gap={2}>
          {candidates.length === 0 ? (
            <Text>
              No open bill of {money(c.amount_cents)} or less. A charge pays one or several whole bills whose payable amounts add up to the charge.
            </Text>
          ) : (
            <>
              <MultiSelector
                handleRef={selectorRef}
                label="Bill this charge paid"
                description="Choose one bill, or several whose payable amounts add up to the charge."
                placeholder="Choose one or more bills"
                triggerDisplay="labels"
                hasClear
                value={selectedBills}
                onChange={(next) => {
                  setSelectedBills(next);
                  const total = candidates
                    .filter((b) => next.includes(b.bill.id))
                    .reduce((s, b) => s + b.payable_cents, 0);
                  if (next.length > 0 && total === c.amount_cents) selectorRef.current?.close();
                }}
                options={candidates.map((b) => ({
                  value: b.bill.id,
                  label: `${b.bill.invoice_number} · ${money(b.payable_cents)}`,
                }))}
              />
              {selectedBills.length > 0 && (
                <Text type="supporting">
                  {matchesTotal
                    ? `Selected ${selectedBills.length === 1 ? '1 bill' : `${selectedBills.length} bills`} · ${money(selectedTotal)} (matches the charge)`
                    : `Selected ${money(selectedTotal)} of ${money(c.amount_cents)} (${
                        selectedTotal < c.amount_cents
                          ? `${money(c.amount_cents - selectedTotal)} short`
                          : `${money(selectedTotal - c.amount_cents)} over`
                      })`}
                </Text>
              )}
            </>
          )}
          <RemittanceChoice vendorId={vendorId} vendorName={vendorName} value={sendRemittance} onChange={setSendRemittance} />
          <HStack gap={2}>
            <Button
              label="Match"
              isDisabled={busy || !matchesTotal}
              clickAction={async () => {
                const input =
                  selectedBills.length === 1
                    ? { charge_id: c.id, bill_id: selectedBills[0]!, send_remittance: sendRemittance }
                    : { charge_id: c.id, bill_ids: selectedBills as [string, ...string[]], send_remittance: sendRemittance };
                if (await act(() => run('card.match_charge', input))) {
                  setSelectedBills([]);
                  setMode(null);
                }
              }}
            />
            <Button
              label="Cancel"
              variant="ghost"
              onClick={() => {
                setSelectedBills([]);
                setMode(null);
              }}
            />
          </HStack>
        </VStack>
      )}
      {mode === 'dismiss' && (
        <VStack gap={2}>
          <TextInput label="Why it pays no bill" value={reason} onChange={setReason} placeholder="e.g. late fee, refunded" />
          <HStack gap={2}>
            <Button
              label="Dismiss"
              isDisabled={busy || !reason.trim()}
              clickAction={async () => {
                if (await act(() => run('card.dismiss_charge', { charge_id: c.id, reason: reason.trim() }))) setMode(null);
              }}
            />
            <Button label="Cancel" variant="ghost" onClick={() => setMode(null)} />
          </HStack>
        </VStack>
      )}
    </VStack>
  );
}
