// The conversation a person has with the vendor on a bill. The words
// written here are what the vendor sees. A rejection, a void, and a
// dispute reason are not, and they are not shown on this tab.
import { useEffect, useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Text } from '@astryxdesign/core/Text';
import { TextArea } from '@astryxdesign/core/TextArea';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { Allowed } from '../permissions';

interface Attachment {
  document_id: string;
  filename: string;
  kind: string;
}

interface Message {
  id: string;
  direction: 'to_vendor' | 'from_vendor';
  body: string;
  author_actor: string;
  author_name: string | null;
  created_at: string;
  attachments: Attachment[];
}

interface Notice {
  id: string;
  message_id: string;
  email: string;
  status: string;
  reason: string | null;
}

interface Draft {
  body: string;
}

interface Thread {
  messages: Message[];
  draft: Draft | null;
  notices: Notice[];
}

const NOTICE: Record<string, string> = {
  queued: 'queued',
  sending: 'sending',
  sent: 'sent',
  logged: 'logged',
  failed: 'failed',
  cancelled: 'not sent',
  unknown: 'delivery uncertain',
};

export function VendorMessages({
  billId,
  documents,
  onChanged,
}: {
  billId: string;
  documents: { id: string; filename: string }[];
  /** After a message is sent: what the vendor sees on the bill has changed. */
  onChanged: () => void;
}) {
  const [thread, setThread] = useState<Thread | null>(null);
  const [text, setText] = useState<string | null>(null);
  const [picked, setPicked] = useState<string[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  function load() {
    run<Thread>('bill.messages', { bill_id: billId })
      .then((response) => {
        const result = response.result;
        setThread(result);
        setText((current) => current ?? result.draft?.body ?? '');
        setError(null);
      })
      .catch((e) => setError(e instanceof Error ? e.message : 'Could not load messages.'));
  }

  useEffect(() => {
    let cancel = false;
    run<Thread>('bill.messages', { bill_id: billId })
      .then((response) => {
        if (cancel) return;
        const result = response.result;
        setThread(result);
        setText((current) => current ?? result.draft?.body ?? '');
        setError(null);
      })
      .catch((e) => {
        if (!cancel) setError(e instanceof Error ? e.message : 'Could not load messages.');
      });
    return () => {
      cancel = true;
    };
  }, [billId]);

  function toggle(id: string) {
    setPicked((current) => {
      if (current.includes(id)) return current.filter((item) => item !== id);
      if (current.length >= 5) return current;
      return [...current, id];
    });
  }

  async function saveDraft() {
    const body = (text ?? '').trim();
    if (!body) return;
    setBusy(true);
    setError(null);
    try {
      await run('bill.message_draft', { bill_id: billId, body });
      load();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  async function send() {
    const body = (text ?? '').trim();
    if (!body) return;
    setBusy(true);
    setError(null);
    try {
      await run('bill.message_send', {
        bill_id: billId,
        body,
        ...(picked.length > 0 ? { document_ids: picked as [string] } : {}),
      });
      setText('');
      setPicked([]);
      load();
      onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  const body = (text ?? '').trim();
  return (
    <VStack gap={4}>
      <Heading level={2}>Message the vendor</Heading>
      <Text type="supporting">
        What you write here is what the vendor sees. A rejection, a void, or a dispute reason is not.
      </Text>
      {error && <Banner status="error" title={error} />}
      {thread === null && !error && <Text type="supporting">Loading messages…</Text>}
      {thread && thread.messages.length === 0 && <Text type="supporting">No messages yet.</Text>}
      {thread &&
        thread.messages.map((message) => (
          <VStack key={message.id} gap={1}>
            <Text weight="semibold">
              {message.direction === 'to_vendor' ? 'To the vendor' : 'From the vendor'}
            </Text>
            <Text className="payvy-message-body">{message.body}</Text>
            {message.attachments.map((file) => (
              <Text key={file.document_id} type="supporting">
                {file.filename}
              </Text>
            ))}
            <Text type="supporting">
              {message.author_name ?? message.author_actor} · {new Date(message.created_at).toLocaleString()}
            </Text>
            {thread.notices
              .filter((notice) => notice.message_id === message.id)
              .map((notice) => (
                <Text key={notice.id} type="supporting">
                  Email to {notice.email}: {NOTICE[notice.status] ?? notice.status}
                  {notice.reason ? ` (${notice.reason})` : ''}
                </Text>
              ))}
          </VStack>
        ))}
      <Allowed command="bill.message_draft">
        <VStack gap={3}>
          <TextArea
            label="Message"
            value={text ?? ''}
            onChange={setText}
            description="Sent only when you choose Message vendor. Saving a draft does not email anyone."
          />
          {documents.length > 0 && (
            <VStack gap={2}>
              <Text type="supporting">Attach files from this bill, up to 5. The vendor can open what you attach.</Text>
              <HStack gap={2} wrap="wrap">
                {documents.map((doc) => {
                  const on = picked.includes(doc.id);
                  return (
                    <Button
                      key={doc.id}
                      label={on ? `Remove ${doc.filename}` : `Attach ${doc.filename}`}
                      variant={on ? 'primary' : 'secondary'}
                      size="sm"
                      onClick={() => toggle(doc.id)}
                    />
                  );
                })}
              </HStack>
            </VStack>
          )}
          <HStack gap={2}>
            <Button label="Save draft" variant="secondary" isDisabled={busy || body.length === 0} clickAction={saveDraft} />
            <Allowed command="bill.message_send">
              <Button label="Message vendor" variant="primary" isDisabled={busy || body.length === 0} clickAction={send} />
            </Allowed>
          </HStack>
        </VStack>
      </Allowed>
    </VStack>
  );
}
