import { ReviewSettings } from '../documents/ReviewSettings';
import { useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { HStack } from '@astryxdesign/core/HStack';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { useCan } from '../permissions';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run, type Me } from '../api/client';
import { date } from '../money';
import { Page } from '../Page';
import { useSession } from '../session';

type Organization = Me['organization'];

/** Mirrors org.update's check; the server still decides. */
const NAME_MAX = 100;

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

const zoneHelp = "Dates in rules, such as waiting until a purchase order's period ends, are read in this time zone.";

export function CompanySettings() {
  const { me } = useSession();
  const can = useCan();
  if (can('org.set_time_zone')) return <EditCompanySettings />;
  return (
    <Page title="Company" narrow>
      <Card><VStack gap={3}>
        <MetadataList>
          <MetadataListItem label="Company name">{me.organization.name}</MetadataListItem>
          <MetadataListItem label="Time zone">{me.organization.time_zone}</MetadataListItem>
        </MetadataList>
        <Text type="supporting">{zoneHelp}</Text>
      </VStack></Card>
    </Page>
  );
}

function EditCompanySettings() {
  const { me, setMe } = useSession();
  const toast = useToast();
  const org = me.organization;
  const [editedName, setName] = useState<string | null>(null);
  const name = editedName ?? org.name;
  const [saveError, setSaveError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const trimmed = name.trim();
  const tooLong = [...trimmed].length > NAME_MAX;
  const changed = trimmed !== org.name;

  async function save() {
    setBusy(true);
    setSaveError(null);
    try {
      const r = await run<{ organization: Organization }>('org.update', { name: trimmed });
      const next = r.result.organization;
      setName(null);
      setMe({ ...me, organization: next });
      toast({ body: `Renamed to ${next.name}` });
    } catch (e) {
      setSaveError(message(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Page title="Company" narrow description="Your company's name and calendar settings.">
      <Card>
        <form
          onSubmit={(e) => {
            e.preventDefault();
            if (changed && trimmed && !tooLong && !busy) void save();
          }}
        >
          <VStack gap={4}>
            <TextInput
              label="Company name"
              value={name}
              onChange={setName}
              isRequired
              isDisabled={busy}
              description="Bills, vendors and the record stay as they are."
            />
            {!trimmed && <Banner status="warning" title="The name can't be empty" />}
            {tooLong && <Banner status="warning" title={`The name can be at most ${NAME_MAX} characters`} />}
            {saveError && <Banner status="error" title={saveError} />}
            <MetadataList>
              <MetadataListItem label="Created">{date(org.created_at)}</MetadataListItem>
            </MetadataList>
            <HStack gap={2}>
              <Button
                label="Save"
                type="submit"
                variant="primary"
                isDisabled={busy || !changed || !trimmed || tooLong}
              />
              {changed && (
                <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={() => setName(null)} />
              )}
            </HStack>
          </VStack>
        </form>
      </Card>
      <TimeZoneSetting org={org} onSaved={(next, today) => setMe({ ...me, organization: next, today })} />
      <ReviewSettings />
    </Page>
  );
}

function TimeZoneSetting({ org, onSaved }: { org: Organization; onSaved: (org: Organization, today: Me['today']) => void }) {
  const [editedZone, setSelected] = useState<string | null>(null);
  const selected = editedZone ?? org.time_zone;
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const toast = useToast();
  const browserZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
  const options = [...new Set(['UTC', ...Intl.supportedValuesOf('timeZone'), org.time_zone, browserZone])];

  async function save() {
    setBusy(true);
    setError('');
    try {
      const { result } = await run<{ organization: Organization; today: Me['today'] }>('org.set_time_zone', { time_zone: selected });
      onSaved(result.organization, result.today);
      setSelected(null);
      toast({ body: 'Time zone saved' });
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card><VStack gap={3}>
      <Selector label="Time zone" hasSearch searchPlaceholder="Search time zones" options={options}
        value={selected} onChange={setSelected} description={zoneHelp} isDisabled={busy} />
      {org.time_zone === 'UTC' && browserZone !== 'UTC' && selected !== browserZone && (
        <Button label={`Use browser time zone (${browserZone})`} variant="ghost"
          onClick={() => setSelected(browserZone)} isDisabled={busy} />
      )}
      {error && <Banner status="error" title={error} />}
      <Button label="Save time zone" variant="primary" isDisabled={busy || selected === org.time_zone}
        onClick={save} />
    </VStack></Card>
  );
}
