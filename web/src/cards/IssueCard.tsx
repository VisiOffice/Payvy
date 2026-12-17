import { useState } from 'react';
import { Button } from '@astryxdesign/core/Button';
import { Banner } from '@astryxdesign/core/Banner';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { MultiSelector } from '@astryxdesign/core/MultiSelector';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { cardFunding } from './funding';
import { preview, run } from '../api/client';
import type { CommandInputs } from '../api/commands.gen';

type Option = { value: string; label: string };
type Input = CommandInputs['vendor.issue_card'];

export interface CardBankOption {
  connection_id: string;
  provider: string;
  provider_name: string;
  account_name: string;
}

interface MercuryHolder {
  user_id: string;
  first_name: string;
  last_name: string;
}

interface AirwallexHolder {
  cardholder_id: string;
  email?: string | null;
  status: string;
  kind: string;
}

interface Options {
  provider?: 'mercury' | 'airwallex';
  connection_id?: string;
  holders: (MercuryHolder | AirwallexHolder)[];
  checking_accounts?: { id: string; name: string }[];
  delegate_cardholder_id?: string | null;
}

interface Reviewed {
  input: Input;
  token: string;
  name: string;
  replaces: string | null;
  interval: string;
}

export function IssueCard({
  vendorId,
  cardBanks = [],
  sites,
  pos,
  loadScopes,
  refresh,
}: {
  vendorId: string;
  cardBanks?: CardBankOption[];
  sites: Option[];
  pos: Option[];
  loadScopes: () => Promise<void>;
  refresh: () => Promise<void>;
}) {
  const [options, setOptions] = useState<Options>();
  const [connectionId, setConnectionId] = useState<string>();
  const [holder, setHolder] = useState<string>();
  const [delegateEmail, setDelegateEmail] = useState('');
  const [kind, setKind] = useState<'debit' | 'credit'>('credit');
  const [account, setAccount] = useState<string>();
  const [scope, setScope] = useState('general');
  const [ids, setIds] = useState<string[]>([]);
  const [review, setReview] = useState<Reviewed>();
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [busy, setBusy] = useState(false);
  const scoped = scope === 'sites' ? sites : pos;

  async function loadBankOptions(conn?: string) {
    const response = await run<Options>('bank.card_holders', {
      ...(conn ? { connection_id: conn } : {}),
      include_accounts: true,
    });
    const res = response.result;
    setOptions(res);
    setConnectionId(res.connection_id ?? conn);
    if (res.provider === 'airwallex') {
      const awxHolders = res.holders as AirwallexHolder[];
      setHolder(res.delegate_cardholder_id ?? awxHolders[0]?.cardholder_id);
    } else {
      setHolder(undefined);
    }
    setAccount(undefined);
    setKind('credit');
    setReview(undefined);
  }

  async function open() {
    setError('');
    setNotice('');
    setHolder(undefined);
    setDelegateEmail('');
    setAccount(undefined);
    setKind('credit');
    setScope('general');
    setIds([]);
    setReview(undefined);
    try {
      const initialConn = cardBanks[0]?.connection_id;
      await Promise.all([loadBankOptions(initialConn), loadScopes()]);
    } catch (e) {
      setError((e as Error).message);
    }
  }

  async function createDelegate() {
    setError('');
    setBusy(true);
    try {
      await run('bank.create_cardholder', {
        ...(connectionId ? { connection_id: connectionId } : {}),
        email: delegateEmail.trim(),
      });
      setDelegateEmail('');
      await loadBankOptions(connectionId);
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  }

  async function save() {
    setError('');
    setBusy(true);
    try {
      if (!review) {
        const isAirwallex = options?.provider === 'airwallex';
        const input: Input = isAirwallex
          ? {
              vendor_id: vendorId,
              ...(connectionId ? { connection_id: connectionId } : {}),
              ...(holder ? { cardholder_id: holder } : {}),
              ...(scope === 'sites' && { site_ids: ids }),
              ...(scope === 'pos' && { po_ids: ids }),
            }
          : {
              vendor_id: vendorId,
              ...(connectionId ? { connection_id: connectionId } : {}),
              user_id: holder!,
              kind,
              ...(kind === 'debit' && { account_id: account! }),
              ...(scope === 'sites' && { site_ids: ids }),
              ...(scope === 'pos' && { po_ids: ids }),
            };
        const result = await preview<{ nickname: string; replaces_last_four: string | null; interval?: string }>(
          'vendor.issue_card',
          input,
        );
        if (!result.confirm_token) throw new Error('Refresh the card preview to confirm it.');
        setReview({
          input,
          token: result.confirm_token,
          name: result.result.nickname,
          replaces: result.result.replaces_last_four,
          interval: result.result.interval ?? (isAirwallex ? 'all_time' : 'yearly'),
        });
      } else {
        const { result } = await run<{ state: string; next: string; card?: { last_four: string } }>(
          'vendor.issue_card',
          review.input,
          review.token,
        );
        setOptions(undefined);
        setReview(undefined);
        setNotice(result.card ? `Issued card ••${result.card.last_four}. ${result.next}` : result.next);
        await refresh();
      }
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  }

  const isAirwallex = options?.provider === 'airwallex';
  const mercuryHolders = !isAirwallex ? ((options?.holders ?? []) as MercuryHolder[]) : [];
  const airwallexHolders = isAirwallex ? ((options?.holders ?? []) as AirwallexHolder[]) : [];
  const holderName = mercuryHolders.find((h) => h.user_id === holder);
  const awxHolder = airwallexHolders.find((h) => h.cardholder_id === holder);
  const startingLimit = review?.interval === 'all_time' ? '$0.00 all-time' : '$0.00 yearly';

  return (
    <>
      <Button label="Issue a virtual card" variant="secondary" size="sm" clickAction={open} />
      {notice && <Text>{notice}</Text>}
      {!options && error && <Banner status="error" title={error} />}
      {options && (
        <Dialog
          isOpen
          purpose="form"
          width={480}
          onOpenChange={(v) => {
            if (!v && !busy) setOptions(undefined);
          }}
        >
          <DialogHeader title={review ? 'Review virtual card' : 'Issue a virtual card'} />
          <VStack gap={3} padding={3}>
            {review ? (
              <MetadataList>
                <MetadataListItem label="Card">{review.name}</MetadataListItem>
                {isAirwallex ? (
                  <>
                    <MetadataListItem label="Bank">Airwallex</MetadataListItem>
                    <MetadataListItem label="Cardholder">
                      {awxHolder?.email ? `${awxHolder.email} (Delegate)` : `Delegate · ${holder}`}
                    </MetadataListItem>
                  </>
                ) : (
                  <>
                    <MetadataListItem label="Cardholder">
                      {holderName?.first_name} {holderName?.last_name}
                    </MetadataListItem>
                    <MetadataListItem label="Account">
                      {kind === 'credit'
                        ? 'Mercury credit'
                        : options.checking_accounts?.find((a) => a.id === account)?.name}
                    </MetadataListItem>
                  </>
                )}
                <MetadataListItem label="Scope">
                  {scope === 'general'
                    ? 'Any bill for this vendor'
                    : scoped
                        .filter((o) => ids.includes(o.value))
                        .map((o) => o.label)
                        .join(', ')}
                </MetadataListItem>
                {review.replaces && (
                  <MetadataListItem label="Replaces">General card ••{review.replaces}</MetadataListItem>
                )}
                <MetadataListItem label="Funding">
                  <VStack gap={0}>
                    <Text>{cardFunding.per_bill.name}</Text>
                    <Text type="supporting">{cardFunding.per_bill.description}</Text>
                  </VStack>
                </MetadataListItem>
                <MetadataListItem label="Starting limit">{startingLimit}</MetadataListItem>
              </MetadataList>
            ) : (
              <>
                {cardBanks.length > 1 && (
                  <Selector
                    label="Bank"
                    value={connectionId}
                    onChange={(v) => {
                      setError('');
                      void loadBankOptions(v).catch((e) => setError((e as Error).message));
                    }}
                    options={cardBanks.map((b) => ({
                      value: b.connection_id,
                      label: `${b.provider_name} · ${b.account_name}`,
                    }))}
                  />
                )}
                {isAirwallex ? (
                  airwallexHolders.length > 0 ? (
                    <Selector
                      label="Delegate cardholder"
                      value={holder}
                      onChange={setHolder}
                      placeholder="Choose a READY delegate cardholder"
                      options={airwallexHolders.map((h) => ({
                        value: h.cardholder_id,
                        label: h.email ? `${h.email} (${h.cardholder_id})` : h.cardholder_id,
                      }))}
                    />
                  ) : (
                    <VStack gap={2}>
                      <Text type="supporting">
                        Airwallex issues non-personalized business cards under a READY delegate cardholder. Create one
                        to continue; Payvy stores only its ID.
                      </Text>
                      <TextInput
                        label="Delegate cardholder email"
                        value={delegateEmail}
                        onChange={setDelegateEmail}
                        placeholder="cards@company.com"
                        isDisabled={busy}
                      />
                      <HStack>
                        <Button
                          label="Create delegate cardholder"
                          variant="secondary"
                          size="sm"
                          isDisabled={busy || !delegateEmail.trim().includes('@')}
                          clickAction={createDelegate}
                        />
                      </HStack>
                    </VStack>
                  )
                ) : (
                  <>
                    <Selector
                      label="Cardholder"
                      value={holder}
                      onChange={setHolder}
                      placeholder="Choose a Mercury user"
                      options={mercuryHolders.map((h) => ({
                        value: h.user_id,
                        label: [h.first_name, h.last_name].join(' '),
                      }))}
                    />
                    <Selector
                      label="Card type"
                      value={kind}
                      onChange={(v) => setKind(v as typeof kind)}
                      options={[
                        { value: 'credit', label: 'Mercury credit' },
                        { value: 'debit', label: 'Debit' },
                      ]}
                    />
                    {kind === 'debit' && (
                      <Selector
                        label="Checking account"
                        value={account}
                        onChange={setAccount}
                        placeholder="Choose an account"
                        options={(options.checking_accounts ?? []).map((a) => ({ value: a.id, label: a.name }))}
                      />
                    )}
                  </>
                )}
                <Selector
                  label="Use this card for"
                  value={scope}
                  onChange={(v) => {
                    setScope(v);
                    setIds([]);
                  }}
                  options={[
                    { value: 'general', label: 'Any bill for this vendor' },
                    { value: 'sites', label: 'Specific sites' },
                    { value: 'pos', label: 'Specific purchase orders' },
                  ]}
                />
                {scope !== 'general' && (
                  <MultiSelector
                    label={scope === 'sites' ? 'Sites' : 'Purchase orders'}
                    value={ids}
                    onChange={setIds}
                    options={scoped}
                  />
                )}
              </>
            )}
            {error && <Banner status="error" title={error} />}
            <HStack gap={2} hAlign="end">
              <Button
                label={review ? 'Back' : 'Cancel'}
                variant="ghost"
                isDisabled={busy}
                onClick={() => (review ? setReview(undefined) : setOptions(undefined))}
              />
              <Button
                label={review ? 'Confirm and issue card' : 'Review card'}
                variant="primary"
                isDisabled={
                  busy ||
                  !holder ||
                  (!isAirwallex && kind === 'debit' && !account) ||
                  (scope !== 'general' && !ids.length)
                }
                clickAction={save}
              />
            </HStack>
          </VStack>
        </Dialog>
      )}
    </>
  );
}
