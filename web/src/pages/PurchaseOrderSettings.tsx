// Settings > Purchase orders: the company-wide switch and default PO policies.
// Off (the default) refuses every PO change and never blocks a payment. On,
// each vendor's own settings decide whether its bills need a PO, at once for
// bills in flight. Only a person who is an admin changes them (po.configure,
// po.policy_set).
import { useCallback, useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Card } from '@astryxdesign/core/Card';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Switch } from '@astryxdesign/core/Switch';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { useToast } from '@astryxdesign/core/Toast';
import { Page } from '../Page';
import { run } from '../api/client';
import { useCan } from '../permissions';
import { PoSourceGrants } from './PoSourceGrants';

interface Settings { enabled: boolean; updated_by: string | null; updated_at: string | null }
interface CompanyPolicy {
  version: number;
  funding_counts: 'settled' | 'held';
  updated_by: string | null;
}

export function PurchaseOrderSettings() {
  const [data, setData] = useState<Settings | null>(null);
  const [policy, setPolicy] = useState<CompanyPolicy | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const canPolicy = useCan()('po.policy_set');
  const toast = useToast();
  const load = useCallback(async () => {
    try {
      const s = (await run<Settings>('po.settings', {})).result;
      setData(s);
      if (s.enabled) {
        setPolicy((await run<CompanyPolicy>('po.policy_get', {})).result);
      } else {
        setPolicy(null);
      }
      setError(null);
    } catch (e) { setError(e instanceof Error ? e.message : String(e)); }
  }, []);
  useEffect(() => { void load(); }, [load]);
  async function change(enabled: boolean) {
    setBusy(true);
    try {
      const s = (await run<Settings>('po.configure', { enabled })).result;
      setData(s);
      if (s.enabled) {
        setPolicy((await run<CompanyPolicy>('po.policy_get', {})).result);
      } else {
        setPolicy(null);
      }
      toast({ body: enabled ? 'Purchase orders are on' : 'Purchase orders are off' });
    } catch (e) { toast({ body: e instanceof Error ? e.message : String(e), type: 'error' }); await load(); }
    finally { setBusy(false); }
  }
  async function saveFundingCounts(funding_counts: 'settled' | 'held') {
    setBusy(true);
    try {
      setPolicy((await run<CompanyPolicy>('po.policy_set', { funding_counts })).result);
      toast({ body: 'Company default PO policy saved' });
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
      await load();
    } finally {
      setBusy(false);
    }
  }
  return <Page title="Purchase orders" narrow description="Match bills against what each vendor is authorized to bill.">
    {error && <Banner status="error" title="Couldn't load purchase order settings" description={error} />}
    {!data && !error && <Spinner label="Loading purchase order settings" />}
    {data && <VStack gap={4}>
      <Card><Switch label="Use purchase orders" value={data.enabled} isDisabled={busy} changeAction={change}
        description="When on, vendors can require a PO, and bills for those vendors can't be paid until they're matched to one or someone permits the exception." /></Card>
      <Text type="supporting">Whether a vendor requires a PO, and how far a bill may run over, is set on each vendor and applies at once, including to bills already waiting. Whoever prepared a bill can't permit its exception, and whoever permits it can't release that bill.</Text>
      <Text type="supporting">Turning purchase orders off hides them and lifts the payment check; nothing is deleted. Rejecting or voiding a bill still returns what it reserved.</Text>
      {data.enabled && policy && (
        <Card>
          <VStack gap={3}>
            <HStack gap={2} vAlign="center" wrap="wrap">
              <Heading level={2}>Company default policy</Heading>
              <Badge label={policy.version === 0 ? 'Defaults' : `Version ${policy.version}`} />
            </HStack>
            <Text type="supporting">Applies to new bills for vendors without their own policy version. Bills already entered keep the version they pinned.</Text>
            <Selector
              label="What customer funding counts"
              value={policy.funding_counts}
              isDisabled={busy || !canPolicy}
              onChange={(v) => void saveFundingCounts(v as 'settled' | 'held')}
              options={[
                { value: 'settled', label: 'Settled only (default)', description: 'Only a live paid-in-full customer payment satisfies funding.' },
                { value: 'held', label: 'Held or settled', description: 'Secured funds (card hold, pending ACH, escrow) or settled payment satisfy funding.' },
              ]}
            />
          </VStack>
        </Card>
      )}
      {data.enabled && <PoSourceGrants />}
      {data.updated_by && <Text type="supporting">Last changed by {data.updated_by}{data.updated_at ? ` · ${new Date(data.updated_at).toLocaleString()}` : ''}</Text>}
    </VStack>}
  </Page>;
}
