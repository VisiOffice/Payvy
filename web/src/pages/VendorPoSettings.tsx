// A vendor's purchase-order rules, on its own page: whether its bills
// require a PO, whether they wait for the customer to fund them, and how
// far a bill may run over a PO (overage caps). Only shown when purchase
// orders are on for the company; only an admin changes them
// (po.set_vendor_settings). Caps are pinned onto each PO revision when it
// is made, so changing them here never rewrites an existing PO.
import { useCallback, useEffect, useState } from 'react';
import { AlertDialog } from '@astryxdesign/core/AlertDialog';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { HStack } from '@astryxdesign/core/HStack';
import { Selector } from '@astryxdesign/core/Selector';
import { Switch } from '@astryxdesign/core/Switch';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { Allowed, useCan } from '../permissions';
import { run } from '../api/client';
import { cents as toCents, date, dollars } from '../money';
import { ReasonDialog } from '../inbox/ReasonDialog';

export interface FieldExample {
  id: string;
  field: 'po_reference' | 'service_address' | 'vendor_reference';
  quote: string;
  value: string;
  page: number | null;
  grounded: boolean;
  source: string;
  created_by: string;
  created_at: string;
}

const EXAMPLE_FIELD_LABEL: Record<FieldExample['field'], string> = {
  po_reference: 'PO number',
  service_address: 'Service address',
  vendor_reference: 'Vendor reference',
};

interface VendorPo {
  vendor_id: string;
  require_po: boolean;
  require_funding: boolean;
  overage_cents_cap: number | null;
  overage_percent_bp: number | null;
}

interface Sender {
  id: string;
  source: string;
  vendors: { id: string; name: string }[];
  revoked_at: string | null;
  key_revoked: boolean;
}

interface VendorPolicy {
  vendor_id: string;
  version: number;
  over_period: 'flag_only' | 'require_full_cover';
  site_expectation: 'flag_only' | 'enforce';
  quantity_matching: 'flag_only' | 'enforce';
  paid_outside: 'person_confirms' | 'accept_from_source';
  matching: 'plain' | 'suggest' | 'auto';
  period_rule: 'invoice_date' | 'nearest_start';
  reason: string | null;
  updated_by: string | null;
}

export function VendorPoSettings({
  vendorId,
  examples = [],
  onExamplesChanged,
}: {
  vendorId: string;
  examples?: FieldExample[];
  onExamplesChanged?: () => Promise<void> | void;
}) {
  const [on, setOn] = useState<boolean | null>(null);
  const [data, setData] = useState<VendorPo | null>(null);
  const [policy, setPolicy] = useState<VendorPolicy | null>(null);
  const [retiring, setRetiring] = useState<FieldExample | null>(null);
  const [senders, setSenders] = useState<Sender[] | null>(null);
  const [removingSender, setRemovingSender] = useState<Sender | null>(null);
  const canListSenders = useCan()('po.source_list');
  const canEditSenders = useCan()('po.source_add_vendors');
  const canPolicy = useCan()('po.policy_set');
  const [capDollars, setCapDollars] = useState('');
  const [capPercent, setCapPercent] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const toast = useToast();
  const canSet = useCan()('po.set_vendor_settings');

  const load = useCallback(async () => {
    try {
      const settings = (await run<{ enabled: boolean }>('po.settings', {})).result;
      setOn(settings.enabled);
      if (!settings.enabled) return;
      const v = (await run<VendorPo>('po.vendor_settings', { vendor_id: vendorId })).result;
      setData(v);
      if (canListSenders) {
        const s = (await run<{ authorizations: Sender[] }>('po.source_list', {})).result;
        setSenders(s.authorizations.filter(a => !a.revoked_at && !a.key_revoked));
      }
      setPolicy((await run<VendorPolicy>('po.policy_get', { vendor_id: vendorId })).result);
      setCapDollars(v.overage_cents_cap == null ? '' : dollars(v.overage_cents_cap));
      setCapPercent(v.overage_percent_bp == null ? '' : String(v.overage_percent_bp / 100));
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [vendorId, canListSenders]);
  useEffect(() => { void load(); }, [load]);

  async function changeSender(sender: Sender, add: boolean) {
    setBusy(true);
    try {
      await run(add ? 'po.source_add_vendors' : 'po.source_remove_vendors', {
        authorization_id: sender.id, vendor_ids: [vendorId] as [string],
      });
      toast({ body: add ? `${sender.source} can now send purchase orders for this vendor` : `Removed this vendor from ${sender.source}` });
      setRemovingSender(null);
      await load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setBusy(false);
    }
  }

  // Purchase orders off for the company: this vendor has no PO rules to show.
  if (on === false) return null;
  if (error)
    return (
      <section>
        <VStack gap={3}>
          <Banner status="error" title="Couldn't load this vendor's PO settings" description={error} />
        </VStack>
      </section>
    );
  if (!data) return null;

  const capCents = capDollars.trim() === '' ? null : toCents(capDollars);
  const pct = capPercent.trim() === '' ? null : Number(capPercent);
  const capBp = pct === null ? null : Math.round(pct * 100);
  const capsOk =
    (capDollars.trim() === '' || capCents !== null) &&
    (capPercent.trim() === '' || (pct !== null && Number.isFinite(pct) && pct >= 0 && pct <= 100));

  async function save(patch: Partial<VendorPo>) {
    if (!data) return;
    setBusy(true);
    try {
      const next = { ...data, ...patch };
      const r = await run<VendorPo>('po.set_vendor_settings', {
        vendor_id: vendorId,
        require_po: next.require_po,
        require_funding: next.require_funding,
        overage_cents_cap: next.overage_cents_cap,
        overage_percent_bp: next.overage_percent_bp,
      });
      setData(r.result);
      toast({ body: 'PO settings saved' });
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
      await load();
    } finally {
      setBusy(false);
    }
  }

  return (
    <section id="purchase-orders">
      <VStack gap={3}>
        <Card>
          <VStack gap={3}>
            <Switch
              label="Bills from this vendor require a PO"
              value={data.require_po}
              isDisabled={busy || !canSet}
              changeAction={(v: boolean) => void save({ require_po: v })}
              description="Bills that aren't matched to a PO, or aren't fully covered by one, can't be paid until they're matched or a person permits the exception."
            />
            <Switch
              label="Wait for the customer to fund the bill"
              value={data.require_funding}
              isDisabled={busy || !canSet}
              changeAction={(v: boolean) => void save({ require_funding: v })}
              description="Payment waits until the customer has paid: recorded on the purchase orders the bill is matched to, or as a customer_funded signal on the bill. A report, not verified payment."
            />
            <Text weight="semibold">How far a bill may run over a PO</Text>
            <HStack gap={2} wrap="wrap" vAlign="end">
              <TextInput
                label="Overage cap ($)"
                value={capDollars}
                onChange={setCapDollars}
                placeholder="Blank = no cap set"
                isDisabled={busy || !canSet}
              />
              <TextInput
                label="Overage cap (%)"
                value={capPercent}
                onChange={setCapPercent}
                placeholder="Blank = no cap set"
                isDisabled={busy || !canSet}
              />
              <Allowed command="po.set_vendor_settings">
                <Button
                  label="Save caps"
                  variant="secondary"
                  isDisabled={busy || !capsOk}
                  clickAction={() => void save({ overage_cents_cap: capCents, overage_percent_bp: capBp })}
                />
              </Allowed>
            </HStack>
            {!capsOk && <Banner status="warning" title="Caps are a dollar amount and a percentage from 0 to 100" />}
            <Text type="supporting">
              Zero is the default: no overage at all. If both caps are set, the smaller one governs — a
              $1,000 PO with a $25 cap and a 5% cap may run to $1,025 in total, across every bill, not per
              bill. Leave one cap blank to use only the other; leave both blank for no overage. The caps
              are pinned onto each PO when it is made or revised, so changing them here applies to new and revised POs, never rewrites
              one that already exists.
            </Text>
            {!canSet && <Text type="supporting">Only an admin changes these settings.</Text>}
          </VStack>
        </Card>
        {senders && senders.length > 0 && (
          <Card>
            <VStack gap={3}>
              <Text weight="semibold">Systems that can send purchase orders for this vendor</Text>
              {senders.map((s) => {
                const included = s.vendors.some((v) => v.id === vendorId);
                return (
                  <HStack key={s.id} gap={2} hAlign="between" vAlign="center" wrap="wrap">
                    <Text>
                      {s.source}{' '}
                      <Text type="supporting">{included ? '· can send for this vendor' : '· does not cover this vendor'}</Text>
                    </Text>
                    {canEditSenders && (included
                      ? <Button label="Remove" aria-label={`Remove this vendor from ${s.source}`} variant="ghost" size="sm" isDisabled={busy} onClick={() => setRemovingSender(s)} />
                      : <Button label="Add" aria-label={`Add this vendor to ${s.source}`} variant="secondary" size="sm" isDisabled={busy} clickAction={() => changeSender(s, true)} />)}
                  </HStack>
                );
              })}
            </VStack>
          </Card>
        )}
        {policy && (
          <Card>
            <VStack gap={3}>
              <Text weight="semibold">Matching policies</Text>
              <Switch
                label="An invoice outside a PO's period can't be covered by it"
                value={policy.over_period === 'require_full_cover'}
                isDisabled={busy || !canPolicy}
                changeAction={(v: boolean) => void savePolicy({ over_period: v ? 'require_full_cover' : 'flag_only' })}
                description="Off: an invoice dated outside its PO's service period is flagged beside the bill and never blocks payment. On: it doesn't count as covered, so the bill can't be paid until a person permits it."
              />
              <Switch
                label="Hold extra site invoices and unexpected amounts"
                value={policy.site_expectation === 'enforce'}
                isDisabled={busy || !canPolicy}
                changeAction={(v: boolean) => void savePolicy({ site_expectation: v ? 'enforce' : 'flag_only' })}
              />
              <Switch
                label="Over-billed quantities and rates block payment"
                value={policy.quantity_matching === 'enforce'}
                isDisabled={busy || !canPolicy}
                changeAction={(v: boolean) => void savePolicy({ quantity_matching: v ? 'enforce' : 'flag_only' })}
                description="Off: billing more than the ordered quantity, or at a different rate than the PO line's, is flagged beside the bill. On: it blocks payment until the allocation is reversed or a person permits it."
              />
              <Switch
                label="Accept paid-outside declarations from the PO source without confirming"
                value={policy.paid_outside === 'accept_from_source'}
                isDisabled={busy || !canPolicy}
                changeAction={(v: boolean) => void savePolicy({ paid_outside: v ? 'accept_from_source' : 'person_confirms' })}
                description="Off: a paid-outside declaration needs another person to confirm it before a released bill is marked paid. On: a declaration from the standing-authorization PO source key is effective at once; anyone else's still needs confirming."
              />
              <Selector
                label="Automatic PO matching"
                value={policy.matching}
                isDisabled={busy || !canPolicy}
                onChange={(v) => void savePolicy({ matching: v as VendorPolicy['matching'] })}
                description="Plain: deterministic rule only (no model calls). Suggest (default): a model locates printed text and suggests a PO for a person. Auto: a verified quote reserves automatically as workflow."
                options={[
                  { value: 'plain', label: 'Plain only (no model)' },
                  { value: 'suggest', label: 'Suggest for a person (default)' },
                  { value: 'auto', label: 'Auto-reserve verified matches' },
                ]}
              />
              <Selector
                label="Which period a bill belongs to"
                value={policy.period_rule}
                isDisabled={busy || !canPolicy}
                onChange={(v) => void savePolicy({ period_rule: v as VendorPolicy['period_rule'] })}
                description="Nearest: a bill dated up to 14 days before a period starts can belong to it, for vendors that invoice ahead. Set the policy before entering this vendor's bills; bills already entered keep the rule they were created under."
                options={[
                  { value: 'invoice_date', label: 'The period the invoice date falls in' },
                  { value: 'nearest_start', label: 'The period starting nearest the invoice date (for vendors that invoice ahead)' },
                ]}
              />
              <Text type="supporting">
                Policy version {policy.version === 0 ? '0 (the defaults; nobody has set a policy)' : policy.version}
                {policy.updated_by ? `, set by ${policy.updated_by}` : ''}. Every bill keeps the policy version
                in force when it was created, so changing this applies to new bills, never rewrites one
                already in flight.
              </Text>
              {!canPolicy && <Text type="supporting">Only an admin changes policies.</Text>}
            </VStack>
          </Card>
        )}
        <Card>
          <VStack gap={3}>
            <Text weight="semibold">Learned PO matching examples</Text>
            {examples.length === 0 ? (
              <Text type="supporting">
                None yet. When a person matches a bill by hand and tags what on the invoice tied it to the PO, it appears here.
              </Text>
            ) : (
              <VStack gap={2}>
                {examples.map((ex) => (
                  <HStack key={ex.id} gap={2} hAlign="between" vAlign="center" wrap="wrap">
                    <VStack gap={0}>
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Text weight="semibold">{EXAMPLE_FIELD_LABEL[ex.field] ?? ex.field}</Text>
                        <Text>“{ex.quote}”</Text>
                        <Badge
                          label={ex.grounded ? 'Text located' : 'Not located in text'}
                          variant={ex.grounded ? 'success' : 'neutral'}
                        />
                      </HStack>
                      <Text type="supporting">
                        Normalized: {ex.value} · tagged by {ex.created_by} on {date(ex.created_at)}
                      </Text>
                    </VStack>
                    <Allowed command="po.example_retire">
                      <Button label="Retire…" variant="ghost" size="sm" onClick={() => setRetiring(ex)} />
                    </Allowed>
                  </HStack>
                ))}
              </VStack>
            )}
          </VStack>
        </Card>
      </VStack>
      <AlertDialog
        isOpen={removingSender !== null}
        onOpenChange={(open) => !open && !busy && setRemovingSender(null)}
        title={`Remove this vendor from ${removingSender?.source ?? 'this system'}?`}
        description="Its key will no longer create or change this vendor's purchase orders for that source. POs it already sent stay as they are."
        actionLabel="Remove"
        isActionLoading={busy}
        onAction={() => removingSender && changeSender(removingSender, false)}
      />
      {retiring && (
        <ReasonDialog
          title={`Retire example “${retiring.quote}”`}
          actionLabel="Retire"
          isRequired
          onClose={() => setRetiring(null)}
          onSubmit={async (reason) => {
            await run('po.example_retire', { example_id: retiring.id, reason });
            setRetiring(null);
            toast({ body: 'Example retired' });
            await onExamplesChanged?.();
          }}
        />
      )}
    </section>
  );

  async function savePolicy(patch: Partial<Pick<VendorPolicy, 'over_period' | 'site_expectation' | 'quantity_matching' | 'paid_outside' | 'matching' | 'period_rule'>>) {
    setBusy(true);
    try {
      const r = await run<VendorPolicy>('po.policy_set', { vendor_id: vendorId, ...patch });
      setPolicy(r.result);
      toast({ body: 'Matching policy saved' });
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
      await load();
    } finally {
      setBusy(false);
    }
  }
}
