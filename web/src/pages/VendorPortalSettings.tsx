// Settings → Vendor portal: the company's switch (off by default), the name
// portal emails come from, and the reply-to (shared with remittance emails).
import { useCallback, useEffect, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Switch } from '@astryxdesign/core/Switch';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { Page } from '../Page';
import { run } from '../api/client';
import { useCan } from '../permissions';
import { VendorPortalUploads, type UploadSettings } from './VendorPortalUploads';

interface Data {
  settings: {
    enabled: boolean;
    sender_name: string | null;
    reply_to: string | null;
    show_due_dates: boolean;
    show_address_on_remittances: boolean;
    require_payee_approval: boolean;
    updated_by: string | null;
    updated_at: string | null;
  };
  uploads: UploadSettings;
  available: boolean;
  sign_in_page: string | null;
  sender: 'unconfigured' | 'log' | 'email';
}

export function VendorPortalSettings() {
  const [data, setData] = useState<Data | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [senderName, setSenderName] = useState('');
  const [replyTo, setReplyTo] = useState('');
  const canConfigure = useCan()('vendor_portal.configure');
  const toast = useToast();

  const show = (d: Data) => {
    setData(d);
    setSenderName(d.settings.sender_name ?? '');
    setReplyTo(d.settings.reply_to ?? '');
  };
  const load = useCallback(async () => {
    try {
      show((await run<Data>('vendor_portal.settings', {})).result);
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);
  useEffect(() => {
    void load();
  }, [load]);

  async function save(patch: {
    enabled?: boolean;
    sender_name?: string | null;
    reply_to?: string | null;
    show_due_dates?: boolean;
    show_address_on_remittances?: boolean;
    require_payee_approval?: boolean;
  }) {
    if (!data) return;
    setBusy(true);
    try {
      show((await run<Data>('vendor_portal.configure', { enabled: data.settings.enabled, ...patch })).result);
      toast({ body: 'Vendor portal settings saved' });
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
      await load();
    } finally {
      setBusy(false);
    }
  }

  return (
    <Page title="Vendor portal" narrow description="Let your vendors' contacts sign in to see where they stand with you.">
      {error && <Banner status="error" title="Couldn't load vendor portal settings" description={error} />}
      {!data && !error && <Spinner label="Loading" />}
      {data && (
        <VStack gap={4}>
          {!data.available && (
            <Banner
              status="warning"
              title="The vendor portal isn't available on this server"
              description="It needs the web address and outgoing email configured, and PAYVY_PORTAL not set to off."
            />
          )}
          {data.sender === 'log' && (
            <Banner status="warning" title="Development mode: emails are logged" description="Invitations and sign-in links are written to the server log." />
          )}
          <Card>
            <VStack gap={4}>
              <Switch
                label="Turn on the vendor portal"
                value={data.settings.enabled}
                isDisabled={busy || !canConfigure || (!data.available && !data.settings.enabled)}
                changeAction={(enabled) => save({ enabled })}
                description="Contacts you add on a vendor's page can then be invited and sign in with an emailed link. Turning it off signs everyone out and cancels unused links at once."
              />
              <Switch
                label="Show due dates"
                value={data.settings.show_due_dates}
                isDisabled={busy || !canConfigure}
                changeAction={(show_due_dates) => save({ show_due_dates })}
                description="Vendors see each invoice's due date, labeled due. This is when the invoice is due, not a date you promise to pay. Off by default."
              />
              <Switch
                label="Print the portal address on remittance emails"
                value={data.settings.show_address_on_remittances}
                isDisabled={busy || !canConfigure}
                changeAction={(show_address_on_remittances) => save({ show_address_on_remittances })}
                description="Written out in the footer, not as a link, so a payment email does not ask a vendor to click. Off by default. The email still has no account digits and no attachment."
              />
              <CheckboxInput
                label="Require a person to accept bank details vendors enter"
                value={data.settings.require_payee_approval}
                isDisabled={busy || !canConfigure}
                onChange={(require_payee_approval) => save({ require_payee_approval })}
                description="Off by default: bank details a vendor's contact enters take effect at once, and the vendor's other contacts and remittance address are emailed. You see each change in Waiting on you. On: they wait until a person here accepts them. Payments already released keep their destination either way."
              />
              {data.sign_in_page && (
                <Text type="supporting">Vendors sign in at {data.sign_in_page}.</Text>
              )}
              <TextInput
                label="Sender name"
                value={senderName}
                onChange={setSenderName}
                placeholder="Your company's name"
                description="The name portal emails come from. Blank uses your company's name."
                isDisabled={!canConfigure}
              />
              <TextInput
                label="Reply-to (optional)"
                value={replyTo}
                onChange={setReplyTo}
                placeholder="ap@yourcompany.example"
                description="Where a vendor's reply goes. The same address remittance emails use."
                isDisabled={!canConfigure}
              />
              {canConfigure && (
                <Button
                  label="Save"
                  variant="secondary"
                  size="sm"
                  isDisabled={
                    busy ||
                    ((senderName.trim() || null) === data.settings.sender_name && (replyTo.trim() || null) === data.settings.reply_to)
                  }
                  clickAction={() => save({ sender_name: senderName.trim() || null, reply_to: replyTo.trim() || null })}
                />
              )}
            </VStack>
          </Card>
          <VendorPortalUploads key={JSON.stringify(data.uploads)} uploads={data.uploads} onSaved={() => void load()} />
          {data.settings.updated_by && (
            <Text type="supporting">
              Last changed by {data.settings.updated_by}
              {data.settings.updated_at ? ` · ${new Date(data.settings.updated_at).toLocaleString()}` : ''}
            </Text>
          )}
        </VStack>
      )}
    </Page>
  );
}
