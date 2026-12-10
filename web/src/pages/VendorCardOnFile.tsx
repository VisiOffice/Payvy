// A vendor that keeps one of the company's cards and charges it: which card,
// and the charges Payvy has seen on it. Linking, matching and dismissing are
// a person's (vendor.link_card, card.match_charge, card.dismiss_charge).
import type { ComponentProps } from 'react';
import { useState } from 'react';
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
import { MultiSelector } from '@astryxdesign/core/MultiSelector';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { preview, run } from '../api/client';
import { RemittanceChoice } from '../notifications/RemittanceChoice';
import type { Listed } from '../bills/BillsTable';
import { date, money } from '../money';
import { cardFunding, type FundingMode } from '../cards/funding';
import { IssueCard } from '../cards/IssueCard';
import { Allowed, useCan } from '../permissions';

type CardScope = 'general' | 'pos' | 'sites';
const scopeOptions = [
  { value: 'general', label: 'Any bill (the general card)', description: 'Takes every bill no other card claims.' },
  { value: 'pos', label: 'Specific purchase orders' },
  { value: 'sites', label: 'Specific sites' },
];

export interface CardOnFile extends Record<string, unknown> {
  id: string;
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
  linked_by: string;
  linked_at: string;
  site_ids?: string[];
  sites?: { id: string; name: string }[];
  pos: { po_id: string; po_number: string; service_address: string | null }[];
}

interface VendorPo { id: string; street_key: string | null; po_number: string; service_address: string | null; status: string }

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
  rule: string | null;
  dismissed_reason: string | null;
  link: string | null;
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

function fundingExplanation(review: FundingReview, vendor: string) {
  if (review.mode === 'open') {
    return "Payvy will stop changing this card's limit. Releasing a bill will not make room on the card; set the limit yourself at the bank.";
  }
  const count = review.released_bill_count;
  const chargeable = review.chargeable_cents ?? review.released_waiting_cents;
  if (chargeable === 0) {
    if (count) return "Earlier charges use up what's been released for this card, so the vendor can't charge anything more right now.";
    return "Nothing is released for this card right now, so the vendor can't charge anything until you release a bill.";
  }
  const follows = 'Payvy lowers the limit as each charge pays its bill, and raises it when you release another.';
  // An older server sends neither figure; say only what the limit itself shows.
  if (count == null || chargeable == null)
    return `${vendor} will be able to charge what you've released and they haven't charged yet. ${follows}`;
  const released = count === 1 ? "the bill you've released" : `the ${count} bills you've released`;
  return `${vendor} will be able to charge ${money(chargeable)}: ${released} that they haven't charged yet. ${follows}`;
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

/** What the change does, as figures a person can scan: what the vendor can
 *  charge, which bills that is, and the bank limit before and after. */
function FundingSummary({ review, vendor, bills }: { review: FundingReview; vendor: string; bills: Listed[] | null }) {
  const count = review.released_bill_count;
  const chargeable = review.chargeable_cents ?? review.released_waiting_cents;
  const charging = review.mode === 'per_bill' && chargeable != null && chargeable > 0 && count != null;
  const rows = charging && chargeable === review.released_waiting_cents ? releasedBills(review, bills) : [];
  return (
    <VStack gap={3}>
      {charging ? (
        <VStack gap={1}>
          <Text type="supporting">{vendor} will be able to charge</Text>
          <HStack gap={2} vAlign="center" wrap="wrap">
            <Text size="xl" weight="semibold">{money(chargeable)}</Text>
            <Badge label={count === 1 ? '1 released bill' : `${count} released bills`} variant="info" />
            <Badge label="Not charged yet" variant="neutral" />
          </HStack>
        </VStack>
      ) : (
        <Text>{fundingExplanation(review, vendor)}</Text>
      )}
      {rows.length > 0 && <Table density="compact" columns={billColumns} data={rows} idKey="id" />}
      <MetadataList>
        <MetadataListItem label="Bank limit now">{money(review.before.amountCents)} {review.before.interval}</MetadataListItem>
        <MetadataListItem label="Bank limit after this change">{money(review.after.amountCents)} {review.after.interval}</MetadataListItem>
      </MetadataList>
      {review.mode === 'per_bill' && (
        <Text type="supporting">
          The limit drops as each charge pays its bill and rises when you release another. Yearly is not a yearly allowance: each charge counts against the limit for a year, so a paid amount does not come back the next day.
        </Text>
      )}
    </VStack>
  );
}

export function VendorCardOnFile({
  vendorId,
  vendorName,
  cardsOnFile,
  pendingIssue,
  charges,
  bills,
  onChanged,
}: {
  vendorId: string;
  vendorName: string;
  cardsOnFile: CardOnFile[];
  pendingIssue?: string | null;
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

  async function openChooser() {
    setScope(undefined);
    setCards(null);
    setLinkPos([]);
    setLinkSites([]);
    setChoosing(true);
    setChosen(undefined);
    setError(null);
    try {
      const [r, requiresChoice] = await Promise.all([
        run<{ cards: BankCard[] }>('bank.cards', {}),
        pendingIssue ? Promise.resolve(false) : loadScopes(),
      ]);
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
          {k.target && <Button size="sm" variant="secondary" label={k.last_limit_cents == null ? 'Awaiting confirmation' : `${money(k.last_limit_cents)} yearly`}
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
      {pendingIssue && <Banner status="warning" title="Check the card in Mercury"
        description="Mercury did not confirm whether it created the card. Select the issued card to recover its original scope." />}
      {!choosing && !removing && (
        <HStack gap={2} wrap="wrap">
          <Allowed command="vendor.issue_card">
            {!pendingIssue && <IssueCard vendorId={vendorId} sites={siteOptions} loadScopes={async () => { await loadScopes(); }} refresh={onChanged}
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
          <MetadataListItem label="Bank limit (yearly)">{limitCard.last_limit_cents == null ? 'Awaiting confirmation' : money(limitCard.last_limit_cents)}{limitCard.limit_pending && ' · update pending'}{limitCard.limit_state === 'failed' && ' · update refused'}</MetadataListItem>
          <MetadataListItem label="Target bank limit">{money(limitCard.target.limit_cents)}</MetadataListItem>
          <MetadataListItem label="Waiting bills">{money(limitCard.target.waiting_cents)}</MetadataListItem>
          {!!limitCard.target.offset_window_cents && <MetadataListItem label="Charges offset in the last year">{money(limitCard.target.offset_window_cents)}</MetadataListItem>}
          {!!limitCard.target.expired_unresolved_cents && <MetadataListItem label="Unresolved charges past the yearly window">−{money(limitCard.target.expired_unresolved_cents)}</MetadataListItem>}
          {limitCard.last_drift && <MetadataListItem label="Bank limit differed">{money(limitCard.last_drift.payload.observed.amountCents)} on {date(limitCard.last_drift.at)}</MetadataListItem>}
        </MetadataList>
      </Dialog>}
      {fundingReview && <Dialog isOpen onOpenChange={open => !open && !busy && setFundingReview(null)} purpose="form" width={480}>
        <DialogHeader title={cardFunding[fundingReview.mode].title(fundingReview.card.last_four)} />
        <VStack gap={2} padding={3}>
          {fundingReview.newlyLinked && <Text weight="semibold">How should this card's limit work?</Text>}
          <FundingSummary review={fundingReview} vendor={vendorName} bills={bills} />
          {error && <Banner status="error" title={error} />}
          <HStack gap={2} wrap="wrap">
            <Button label={fundingReview.newlyLinked ? 'Leave the limit at the bank' : 'Cancel'} variant="secondary"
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

      {charges.length > 0 && (
        <VStack gap={2}>
          <Text weight="semibold">Charges</Text>
          {charges.map((c) => (
            <Charge key={c.id} charge={c} bills={bills} busy={busy} act={act} vendorId={vendorId} vendorName={vendorName} />
          ))}
        </VStack>
      )}
    </VStack>
  );
}

function Charge({
  charge: c,
  bills,
  busy,
  act,
  vendorId,
  vendorName,
}: {
  charge: CardCharge;
  bills: Listed[] | null;
  busy: boolean;
  act: (f: () => Promise<unknown>) => Promise<boolean>;
  vendorId: string;
  vendorName: string;
}) {
  const [mode, setMode] = useState<'match' | 'dismiss' | null>(null);
  const [sendRemittance, setSendRemittance] = useState(true);
  const [bill, setBill] = useState<string | undefined>();
  const [reason, setReason] = useState('');
  const candidates = (bills ?? []).filter((b) => b.bill.state === 'open' && b.payable_cents === c.amount_cents);
  const open = !c.bill_id && !c.dismissed_reason && c.status === 'posted';

  return (
    <VStack gap={1}>
      <HStack gap={2} vAlign="center" wrap="wrap">
        <Text>
          {date(c.charged_at)} · {money(c.amount_cents)}
        </Text>
        {c.status === 'pending' && <Badge variant="neutral" label="Pending" />}
        {c.status === 'reversed' && <Badge variant="neutral" label="Reversed" />}
        {c.dismissed_reason && <Badge variant="neutral" label={`Dismissed: ${c.dismissed_reason}`} />}
        {c.bill_id && (
          <Text>
            pays <Link href={`/bills/${c.bill_id}`}>{c.invoice_number ?? 'a bill'}</Link>
            {c.rule === 'amount' ? ' (matched by amount)' : ''}
          </Text>
        )}
        {c.needs && <Badge variant="warning" label="Needs a person" />}
        {c.link && <Link href={c.link}>In Mercury</Link>}
      </HStack>
      {c.needs && <Text type="supporting">{c.needs}</Text>}
      {open && !mode && (
        <HStack gap={2}>
          <Allowed command="card.match_charge">
            <Button label="Match to a bill…" variant="secondary" size="sm" isDisabled={busy} onClick={() => setMode('match')} />
          </Allowed>
          <Allowed command="card.dismiss_charge">
            <Button label="Dismiss…" variant="ghost" size="sm" isDisabled={busy} onClick={() => setMode('dismiss')} />
          </Allowed>
        </HStack>
      )}
      {mode === 'match' && (
        <VStack gap={2}>
          {candidates.length === 0 ? (
            <Text>No open bill of {money(c.amount_cents)}. A charge pays one whole bill; correct the bill's amount first if the vendor charged differently.</Text>
          ) : (
            <Selector
              label="Bill this charge paid"
              placeholder="Choose a bill"
              value={bill}
              onChange={setBill}
              options={candidates.map((b) => ({ value: b.bill.id, label: `${b.bill.invoice_number} · ${money(b.bill.amount_cents)}` }))}
            />
          )}
          <RemittanceChoice vendorId={vendorId} vendorName={vendorName} value={sendRemittance} onChange={setSendRemittance} />
          <HStack gap={2}>
            <Button
              label="Match"
              isDisabled={busy || !bill}
              clickAction={async () => {
                if (await act(() => run('card.match_charge', { charge_id: c.id, bill_id: bill!, send_remittance: sendRemittance }))) setMode(null);
              }}
            />
            <Button label="Cancel" variant="ghost" onClick={() => setMode(null)} />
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
