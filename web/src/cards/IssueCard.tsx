import { useState } from 'react';
import { Button } from '@astryxdesign/core/Button';
import { Banner } from '@astryxdesign/core/Banner';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { MultiSelector } from '@astryxdesign/core/MultiSelector';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { cardFunding } from './funding';
import { preview, run } from '../api/client';
import type { CommandInputs } from '../api/commands.gen';

type Option = { value: string; label: string };
type Input = CommandInputs['vendor.issue_card'];
interface Options {
  holders: { user_id: string; first_name: string; last_name: string }[];
  checking_accounts: { id: string; name: string }[];
}
interface Reviewed {
  input: Input;
  token: string;
  name: string;
  replaces: string | null;
}

export function IssueCard({
  vendorId,
  sites,
  pos,
  loadScopes,
  refresh,
}: {
  vendorId: string;
  sites: Option[];
  pos: Option[];
  loadScopes: () => Promise<void>;
  refresh: () => Promise<void>;
}) {
  const [options, setOptions] = useState<Options>();
  const [holder, setHolder] = useState<string>();
  const [kind, setKind] = useState<'debit' | 'credit'>('credit');
  const [account, setAccount] = useState<string>();
  const [scope, setScope] = useState('general');
  const [ids, setIds] = useState<string[]>([]);
  const [review, setReview] = useState<Reviewed>();
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [busy, setBusy] = useState(false);
  const scoped = scope === 'sites' ? sites : pos;
  async function open() {
    setError('');
    setNotice('');
    setHolder(undefined);
    setAccount(undefined);
    setKind('credit');
    setScope('general');
    setIds([]);
    setReview(undefined);
    try {
      const [response] = await Promise.all([
        run<Options>('bank.card_holders', { include_accounts: true }),
        loadScopes(),
      ]);
      setOptions(response.result);
    } catch (e) {
      setError((e as Error).message);
    }
  }
  async function save() {
    setError('');
    setBusy(true);
    try {
      if (!review) {
        const input: Input = {
          vendor_id: vendorId,
          user_id: holder!,
          kind,
          ...(kind === 'debit' && { account_id: account! }),
          ...(scope === 'sites' && { site_ids: ids }),
          ...(scope === 'pos' && { po_ids: ids }),
        };
        const result = await preview<{ nickname: string; replaces_last_four: string | null }>(
          'vendor.issue_card',
          input,
        );
        if (!result.confirm_token) throw new Error('Refresh the card preview to confirm it.');
        setReview({
          input,
          token: result.confirm_token,
          name: result.result.nickname,
          replaces: result.result.replaces_last_four,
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
  const holderName = options?.holders.find((h) => h.user_id === holder);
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
                <MetadataListItem label="Cardholder">
                  {holderName?.first_name} {holderName?.last_name}
                </MetadataListItem>
                <MetadataListItem label="Account">
                  {kind === 'credit'
                    ? 'Mercury credit'
                    : options.checking_accounts.find((a) => a.id === account)?.name}
                </MetadataListItem>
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
                <MetadataListItem label="Starting limit">$0.00 yearly</MetadataListItem>
              </MetadataList>
            ) : (
              <>
                <Selector
                  label="Cardholder"
                  value={holder}
                  onChange={setHolder}
                  placeholder="Choose a Mercury user"
                  options={options.holders.map((h) => ({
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
                    options={options.checking_accounts.map((a) => ({ value: a.id, label: a.name }))}
                  />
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
                  busy || !holder || (kind === 'debit' && !account) || (scope !== 'general' && !ids.length)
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
