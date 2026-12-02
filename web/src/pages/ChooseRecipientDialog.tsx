// Link a vendor to a recipient that already exists in the connected bank.
// Lists the bank's recipients (`bank.recipients`) and proposes the chosen one
// with `vendor.propose_payee`; a person still accepts it in Waiting on you.
import { useEffect, useMemo, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import type { VendorProposePayeeInput } from '../api/commands.gen';
import { METHOD } from '../inbox/types';
import { useCan } from '../permissions';

interface Recipient {
  id: string;
  name: string;
  active: boolean;
  methods: { method: VendorProposePayeeInput['method']; destination: string }[];
}

type Method = VendorProposePayeeInput['method'];
const SHOWN = 8;
const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

export function ChooseRecipientDialog({ vendor, onClose, onChanged }: {
  vendor: { id: string; name: string };
  onClose: () => void;
  onChanged: () => Promise<void>;
}) {
  const [recipients, setRecipients] = useState<Recipient[] | null>(null);
  const [search, setSearch] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    run<{ recipients: Recipient[] }>('bank.recipients', {})
      .then((r) => { if (active) setRecipients(r.result.recipients.filter((x) => x.active && x.methods.length > 0)); })
      .catch((e) => { if (active) setError(message(e)); });
    return () => { active = false; };
  }, []);

  const found = useMemo(() => {
    const needle = search.trim().toLowerCase();
    const all = recipients ?? [];
    return needle ? all.filter((r) => r.name.toLowerCase().includes(needle)) : all;
  }, [recipients, search]);

  // Whoever may accept a payee does both steps here, with one confirmation:
  // the proposal and the acceptance are still two commands on the record.
  const canAccept = useCan()('vendor.accept_payee');
  const [picked, setPicked] = useState<{ recipient: Recipient; method: Method; destination: string } | null>(null);

  async function confirm() {
    if (!picked) return;
    setBusy(true); setError(null);
    try {
      const r = await run<{ proposal: { id: string } }>('vendor.propose_payee', {
        vendor_id: vendor.id, recipient_id: picked.recipient.id, method: picked.method,
      });
      if (canAccept) await run('vendor.accept_payee', { proposal_id: r.result.proposal.id });
      await onChanged();
      onClose();
    } catch (e) {
      // The proposal may stand even if accepting it failed: show what is there.
      await onChanged().catch(() => {});
      setError(message(e));
    } finally { setBusy(false); }
  }

  const close = () => { if (!busy) onClose(); };
  return (
    <Dialog isOpen onOpenChange={(o) => !o && close()} width={520} purpose="form">
      <DialogHeader title="Choose a recipient from your bank" subtitle={vendor.name} onOpenChange={(o) => !o && close()} />
      <VStack gap={3} padding={4}>
        {picked ? (
          <VStack gap={3}>
            <Text>
              Pay {vendor.name} by {METHOD[picked.method] ?? picked.method} to {picked.recipient.name} {picked.destination}?
            </Text>
            <Text type="supporting">
              {canAccept
                ? 'Check the last four digits against the account you already pay. Bills from this vendor are paid there from now on.'
                : 'This proposes the change. Someone who can release payments accepts it in Waiting on you.'}
            </Text>
            {error && <Banner status="error" title={error} />}
            <HStack gap={2} hAlign="end">
              <Button label="Back" variant="ghost" isDisabled={busy} onClick={() => { setPicked(null); setError(null); }} />
              <Button label={canAccept ? 'Use this account' : 'Propose'} variant="primary" isDisabled={busy} clickAction={confirm} />
            </HStack>
          </VStack>
        ) : (<>
        <Text type="supporting">Pick who you already pay at the bank.</Text>
        <TextInput label="Search recipients" value={search} onChange={setSearch} placeholder={vendor.name} isDisabled={busy} />
        {!recipients && !error && <Spinner label="Loading recipients" />}
        {error && <Banner status="error" title={error} />}
        {recipients && found.length === 0 && (
          <Text type="supporting">{recipients.length === 0 ? 'Your bank has no recipients yet.' : 'No recipient matches that name.'}</Text>
        )}
        {found.slice(0, SHOWN).flatMap((r) => r.methods.map((m) => (
          <HStack key={`${r.id}:${m.method}`} gap={2} vAlign="center">
            <div style={{ flex: '1 1 0', minWidth: 0 }}>
              <VStack gap={0}>
                <Text weight="semibold">{r.name}</Text>
                <Text type="supporting">{METHOD[m.method] ?? m.method} · {m.destination}</Text>
              </VStack>
            </div>
            <div style={{ flex: '0 0 auto' }}>
              <Button label="Choose" aria-label={`Choose ${r.name} by ${METHOD[m.method] ?? m.method}`} variant="secondary" size="sm"
                isDisabled={busy} onClick={() => setPicked({ recipient: r, method: m.method, destination: m.destination })} />
            </div>
          </HStack>
        )))}
        {found.length > SHOWN && <Text type="supporting">Showing {SHOWN} of {found.length}. Search to narrow the list.</Text>}
        <HStack hAlign="end"><Button label="Cancel" variant="ghost" isDisabled={busy} onClick={close} /></HStack>
        </>)}
      </VStack>
    </Dialog>
  );
}
