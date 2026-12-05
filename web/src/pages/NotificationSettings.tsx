import { useCallback, useEffect, useRef, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Switch } from '@astryxdesign/core/Switch';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { useToast } from '@astryxdesign/core/Toast';
import { Page } from '../Page';
import { run } from '../api/client';
import { TextInput } from '@astryxdesign/core/TextInput';
import { Allowed } from '../permissions';
interface Settings { enabled: boolean; reminders: boolean; updated_by: string | null; updated_at: string | null }
interface Data { settings: Settings; sender: 'unconfigured' | 'log' | 'email' }
interface RemitData { settings: { enabled: boolean; reply_to: string | null; updated_by: string | null }; sender: string }
export function NotificationSettings() {
  const [data, setData] = useState<Data | null>(null);
  const [remit, setRemit] = useState<RemitData | null>(null);
  const [replyTo, setReplyTo] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // Latest remittance settings, for changeRemit: two saves in quick
  // succession must build on each other, not on a stale render.
  const remitRef = useRef<RemitData | null>(null);
  const toast = useToast();
  const load = useCallback(async () => {
    try {
      setData((await run<Data>('notification.settings', {})).result);
      const r = (await run<RemitData>('remittance.settings', {})).result;
      remitRef.current = r; setRemit(r); setReplyTo(r.settings.reply_to ?? '');
      setError(null);
    } catch (e) { setError(e instanceof Error ? e.message : String(e)); }
  }, []);
  useEffect(() => { void load(); }, [load]);
  async function change(patch: Partial<Settings>) {
    if (!data) return;
    setBusy(true);
    try {
      const { enabled, reminders } = { ...data.settings, ...patch };
      setData((await run<Data>('notification.configure', { enabled, reminders })).result);
      toast({ body: 'Notification settings saved' });
    } catch (e) { toast({ body: e instanceof Error ? e.message : String(e), type: 'error' }); await load(); }
    finally { setBusy(false); }
  }
  async function changeRemit(patch: { enabled?: boolean; reply_to?: string | null }) {
    const current = remitRef.current;
    if (!current) return;
    setBusy(true);
    try {
      const next = { enabled: current.settings.enabled, reply_to: current.settings.reply_to, ...patch };
      // Record it before the save lands, so a second save started
      // meanwhile builds on this one instead of overwriting it.
      remitRef.current = { ...current, settings: { ...current.settings, ...next } };
      const r = (await run<RemitData>('remittance.configure', next)).result;
      remitRef.current = r; setRemit(r);
      toast({ body: 'Remittance settings saved' });
    } catch (e) { toast({ body: e instanceof Error ? e.message : String(e), type: 'error' }); await load(); }
    finally { setBusy(false); }
  }
  return <Page title="Notifications" narrow description="Let people know when a bill or a request needs their attention.">
    {error && <Banner status="error" title="Couldn't load notification settings" description={error} />}
    {!data && !error && <Spinner label="Loading notifications" />}
    {data && <VStack gap={4}>
      {data.sender === 'unconfigured' && <Banner status="warning" title="Email isn't configured" description="Ask your server administrator to configure the web address and outgoing email before enabling notifications." />}
      {data.sender === 'log' && <Banner status="warning" title="Development mode: emails are logged" description="No email reaches anyone. Delivery history will show Logged only until an outgoing email sender is configured." />}
      <Card><VStack gap={4}>
        <Switch label="Email people when a bill or request needs them" value={data.settings.enabled} isDisabled={busy || data.sender === 'unconfigured'} changeAction={enabled => change({ enabled })}
          description="Notify eligible approvers and payment releasers about bills, and request reviewers and whoever completes requests. Requesters hear when their request is sent back, completed or declined. Turning this on also checks unpaid bills and open requests, never requests already closed. People sign in to review and act; email never approves, completes or pays anything." />
        <Switch label="Remind people about pending approvals" value={data.settings.reminders} isDisabled={busy} changeAction={reminders => change({ reminders })}
          description="Send the first reminder 48 hours after the initial notice, then once a day, up to three reminders per person and approval step, for bills and requests alike. This measures waiting time, not the invoice due date." />
      </VStack></Card>
      <Text type="supporting">Recipients follow the bill's or request's current step, company roles, and approval rules. Notices stop when it moves on or someone loses access. Automatic payment steps don't send a release notice unless they fall back to a person.</Text>
      <Text type="supporting">Open Email activity on a bill, or Emails on a request, to see its delivery history. Turning notifications off pauses pending mail; a message already being sent may still arrive.</Text>
      {data.settings.updated_by && <Text type="supporting">Last changed by {data.settings.updated_by}{data.settings.updated_at ? ` · ${new Date(data.settings.updated_at).toLocaleString()}` : ''}</Text>}
      {remit && <Card><VStack gap={4}>
        <Text weight="semibold">Remittance emails to vendors</Text>
        <Switch label="Email a vendor when its payment goes out" value={remit.settings.enabled} isDisabled={busy || remit.sender === 'unconfigured'} changeAction={enabled => changeRemit({ enabled })}
          description="One email per payment, sent only once the payment is made: when the bank reports it sent, when the vendor's card charge pays the bill, or when a payment made another way is recorded. It says what was paid, how, when, and for which invoice. Nothing is sent for a payment already made before this was turned on." />
        <TextInput label="Reply-to (optional)" value={replyTo} onChange={setReplyTo} placeholder="ap@yourcompany.example"
          description="Where a vendor's reply goes, such as your AP inbox. Blank replies go to the sending address." />
        <Allowed command="remittance.configure">
          <Button label="Save reply-to" variant="secondary" size="sm" isDisabled={busy || (replyTo.trim() || null) === remit.settings.reply_to} clickAction={() => changeRemit({ reply_to: replyTo.trim() || null })} />
        </Allowed>
        <Text type="supporting">Each vendor's address is set on its Payment tab, by a person; a vendor can also be set to always or never receive these, whatever the company setting says.</Text>
      </VStack></Card>}
    </VStack>}
  </Page>;
}
