// A vendor that keeps one of the company's cards and charges it: which card,
// and the charges Payvy has seen on it. Linking, matching and dismissing are
// a person's (vendor.link_card, card.match_charge, card.dismiss_charge).
import type { ComponentProps } from 'react';
import { useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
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
import { IssueCard } from '../cards/IssueCard';
import { Allowed } from '../permissions';

type CardScope = 'general' | 'pos' | 'sites';
const scopeOptions = [
  { value: 'general', label: 'Any bill (the general card)' },
  { value: 'pos', label: 'Specific purchase orders' },
  { value: 'sites', label: 'Specific sites' },
];

export interface CardOnFile {
  id: string;
  last_four: string;
  nickname: string | null;
  kind: string;
  charges_from: string;
  general: boolean;
  funding?: string;
  last_limit_cents?: number | null;
  limit_pending?: boolean;
  limit_state?: string;
  target?: {waiting_cents:number; paired_window_cents:number; aged_unresolved_cents:number; limit_cents:number};
  last_drift?: {at:string; payload:{observed:{amountCents:number}; previous_target_cents:number}};
  linked_by: string;
  linked_at: string;
  site_ids?: string[];
  sites?: { id: string; name: string }[];
  pos: { po_id: string; po_number: string; service_address: string | null }[];
}

interface VendorPo { id: string; po_number: string; service_address: string | null; status: string }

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
  const [fundingReview, setFundingReview] = useState<{card:string; mode:'open'|'per_bill'; token?: string; before:string; after:string} | null>(null);
  async function reviewFunding(card:CardOnFile) {
    const mode = card.funding === 'per_bill' ? 'open' : 'per_bill';
    setError(null);
    try {
      type Limit = {amountCents:number;interval:string};
      const p = await preview<{before:Limit;after:Limit}>('vendor.card_set_funding', {vendor_card_id:card.id,funding:mode});
      const labelLimit = (limit:Limit) => `${money(limit.amountCents)} ${limit.interval}`;
      setFundingReview({card:card.id,mode,token:p.confirm_token,before:labelLimit(p.result.before),after:labelLimit(p.result.after)});
    } catch(e) { setError(message(e)); }
  }
  const [scope, setScope] = useState<CardScope>('general');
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
    try {
      const r = await run<{ purchase_orders: VendorPo[] }>('po.list', { vendor_id: vendorId });
      setVendorPos(r.result.purchase_orders);
      const { result } = await run<{ sites: { id: string; name: string; retired_at: string | null }[] }>(
        'site.list', { vendor_id: vendorId },
      );
      setSiteOptions(result.sites.filter(s => !s.retired_at).map(s => ({ value: s.id, label: s.name })));
    } catch (e) { setError(message(e)); }
  }

  async function openChooser() {
    void loadScopes();
    setScope('general');
    setLinkPos([]);
    setLinkSites([]);
    setChoosing(true);
    setChosen(undefined);
    setError(null);
    try {
      const r = await run<{ cards: BankCard[] }>('bank.cards', {});
      setCards(r.result.cards);
    } catch (e) {
      setError(message(e));
    }
  }

  const usable = (cards ?? []).filter(
    (c) => ['active', 'frozen'].includes(c.status) && !c.on_file_with,
  );

  return (
    <VStack gap={3}>
      {cardsOnFile.length === 0 ? (
        <Text type="supporting">
          None. If {vendorName} keeps one of your cards and charges it, link that card: releasing its bills then sends no
          payment, and Payvy marks a bill paid when a charge plainly pays it.
        </Text>
      ) : (
        <VStack gap={3}>
          {cardsOnFile.map((k) => (
            <VStack key={k.id} gap={1}>
              <MetadataList>
                <MetadataListItem label="Card">{label(k)}</MetadataListItem>
                <MetadataListItem label="Funding">{k.funding === 'per_bill' ? 'Funded by bill' : 'Managed at the bank'}</MetadataListItem>
                {k.target && <>
                  <MetadataListItem label="Last confirmed limit">{k.last_limit_cents == null ? 'Awaiting confirmation' : `${money(k.last_limit_cents)} daily`}{k.limit_pending && ' · update pending'}{k.limit_state === 'failed' && ' · update refused'}</MetadataListItem>
                  <MetadataListItem label="Target daily limit">{money(k.target.limit_cents)}</MetadataListItem>
                  <MetadataListItem label="Waiting bills">{money(k.target.waiting_cents)}</MetadataListItem>
                  {!!k.target.paired_window_cents && <MetadataListItem label="Paired charges in the last 24 hours">{money(k.target.paired_window_cents)}</MetadataListItem>}
                  {!!k.target.aged_unresolved_cents && <MetadataListItem label="Unresolved charges older than 24 hours">−{money(k.target.aged_unresolved_cents)}</MetadataListItem>}
                  {k.last_drift && <MetadataListItem label="Bank limit differed">{money(k.last_drift.payload.observed.amountCents)} on {date(k.last_drift.at)}</MetadataListItem>}
                </>}
                <MetadataListItem label="For">
                  {k.general
                    ? 'Any bill (the general card)'
                    : k.sites?.length ? k.sites.map(s => s.name).join(', ')
                      : k.pos.map((po) => po.service_address ? `${po.po_number} · ${po.service_address}` : po.po_number).join(', ') || 'No purchase orders yet'}
                </MetadataListItem>
                <MetadataListItem label="Linked by">
                  {k.linked_by} on {date(k.linked_at)}
                </MetadataListItem>
              </MetadataList>
              <HStack gap={2} wrap="wrap">
                <Allowed command="vendor.card_set_funding"><Button label="Change funding…" variant="ghost" size="sm" isDisabled={busy} onClick={() => void reviewFunding(k)} /></Allowed>
                <Allowed command="vendor.card_set_pos">
                  <Button label="Change scope…" variant="ghost" size="sm" isDisabled={busy}
                    onClick={() => {
                      void loadScopes();
                      setEditing(k.id);
                      setEditScope(k.general ? 'general' : k.site_ids?.length ? 'sites' : 'pos');
                      setEditSites(k.site_ids ?? []);
                      setEditPos(k.pos.map(po => po.po_id));
                    }} />
                </Allowed>
                {fundingReview?.card === k.id && <VStack gap={2}>
                  <Text>{fundingReview.mode === 'open' ? 'Return control of this limit to the bank' : 'Fund this card only for released bills'}</Text>
                  <Text type="supporting">{fundingReview.before} → {fundingReview.after}</Text>
                  <HStack gap={2}><Button label="Cancel" variant="ghost" onClick={() => setFundingReview(null)} />
                    <Button label="Confirm funding change" isDisabled={busy} onClick={() => void act(() => run('vendor.card_set_funding', {vendor_card_id:k.id,funding:fundingReview.mode},fundingReview.token), () => setFundingReview(null))} /></HStack>
                </VStack>}
                <Allowed command="vendor.unlink_card">
                  <Button label="Remove card" aria-label={`Remove card ${label(k)}`} variant="ghost" size="sm" isDisabled={busy}
                    onClick={() => { setRemoving(k.id); setReason(''); }} />
                </Allowed>
              </HStack>
              {editing === k.id && (
                <VStack gap={2}>
                  <Selector label="This card is for" value={editScope}
                    onChange={(v) => setEditScope(v as typeof editScope)}
                    options={scopeOptions} />
                  {editScope === 'pos' && (
                    <MultiSelector label="Purchase orders" placeholder="Choose purchase orders" value={editPos} onChange={setEditPos}
                      options={(vendorPos ?? []).map((po) => ({ value: po.id, label: po.service_address ? `${po.po_number} · ${po.service_address}` : po.po_number }))} />
                  )}
                  {editScope === 'sites' && <MultiSelector label="Sites" value={editSites} onChange={setEditSites} options={siteOptions} />}
                  <HStack gap={2}>
                    <Button label="Save scope" isDisabled={busy || ((editScope === 'pos' && !editPos.length) || (editScope === 'sites' && !editSites.length))}
                      clickAction={async () => {
                        const saved = await act(() => editScope === 'sites'
                          ? run('vendor.card_set_sites', { vendor_card_id: k.id, site_ids: editSites })
                          : run('vendor.card_set_pos', { vendor_card_id: k.id, po_ids: editScope === 'general' ? [] : editPos }));
                        if (saved) setEditing(null);
                      }} />
                    <Button label="Cancel" variant="ghost" onClick={() => setEditing(null)} />
                  </HStack>
                </VStack>
              )}
            </VStack>
          ))}
          <Text type="supporting">
            Releasing a bill on a card sends no payment: {vendorName} charges it, and Payvy marks the bill paid when the
            charge posts.
          </Text>
        </VStack>
      )}

      {pendingIssue && <Banner status="warning" title="Check the card in Mercury"
        description="Mercury did not confirm whether it created the card. Select the issued card to recover its original scope." />}
      {!choosing && !removing && (
        <HStack gap={2} wrap="wrap">
          <Allowed command="vendor.issue_card">
            {!pendingIssue && <IssueCard vendorId={vendorId} sites={siteOptions} loadScopes={loadScopes} refresh={onChanged}
              pos={(vendorPos ?? []).map(po => ({value:po.id,label:po.po_number}))} />}
          </Allowed>
          <Allowed command="vendor.link_card">
            <Button label={pendingIssue ? "Recover issued card…" : "Link a card…"} variant="secondary" size="sm" isDisabled={busy} onClick={openChooser} />
          </Allowed>
        </HStack>
      )}

      {choosing && (
        <VStack gap={2}>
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
              isDisabled={busy || !chosen || (scope === 'sites' && !linkSites.length) || (scope === 'pos' && linkPos.length === 0)}
              clickAction={async () => {
                await act(() =>
                  run('vendor.link_card', {
                    vendor_id: vendorId, card_id: chosen!,
                    ...(pendingIssue ? {issue_attempt_id:pendingIssue} : from ? { charges_from: from } : {}),
                    ...(scope === 'sites' ? { site_ids: linkSites } : {}),
                    ...(scope === 'pos' ? { po_ids: linkPos as [string, ...string[]] } : {}),
                  }), () => setChoosing(false),
                );
              }}
            />
            <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={() => setChoosing(false)} />
          </HStack>
        </VStack>
      )}

      {removing && (
        <VStack gap={2}>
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
      )}

      {error && <Banner status="error" title={error} />}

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
