import { useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { useNavigate } from 'react-router';
import { run } from '../api/client';
import type { Row } from './InboxViews';

export function MergeDocuments({ docs, reload }: { docs: Row[]; reload: () => void }) {
  const navigate = useNavigate();
  const [open, setOpen] = useState(false);
  const [first, setFirst] = useState('');
  const [second, setSecond] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  async function merge() {
    const a = docs.find(d => d.id === first);
    const b = docs.find(d => d.id === second);
    if (!a || !b) return;
    setBusy(true);
    setError('');
    try {
      await run('document.merge', {
        document_id: a.id, expected_version: a.version,
        other_document_id: b.id, other_expected_version: b.version,
      });
      navigate(`/inbox/${a.id}`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setFirst('');
      setSecond('');
      reload();
    } finally {
      setBusy(false);
    }
  }

  if (!open) {
    return <Button label="Merge documents" variant="secondary" isDisabled={docs.length < 2} onClick={() => setOpen(true)} />;
  }
  const options = (other: string) => docs.map(d => ({ value: d.id, label: d.filename, disabled: d.id === other }));
  return (
    <div className="payvy-merge-panel"><VStack gap={3}>
      <Text type="supporting">
        Join two files that are one invoice. The second file's pages go after the first's, and both original files are kept.
      </Text>
      <div className="payvy-merge-fields" style={{ display: 'flex', gap: 12, alignItems: 'flex-end', flexWrap: 'wrap' }}>
        <Selector label="First document" placeholder="Choose the first file" hasSearch
          options={options(second)} value={first} onChange={setFirst} isDisabled={busy} />
        <Selector label="Append pages from" placeholder="Choose the second file" hasSearch
          options={options(first)} value={second} onChange={setSecond} isDisabled={busy} />
        <Button label="Merge pages" variant="primary" isDisabled={!first || !second || busy} onClick={merge} />
        <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={() => { setOpen(false); setError(''); }} />
      </div>
      {error && <Banner status="error" title={error} />}
    </VStack></div>
  );
}
