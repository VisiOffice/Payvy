import { useState } from 'react';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { HStack } from '@astryxdesign/core/HStack';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import {
  ALLOWED_RULE_KINDS,
  RULE_KIND_LABEL,
  RULE_KIND_SENTENCE,
  type PageRuleKind,
} from '../documents/PageRuleOffer';
import { date } from '../money';
import { Allowed } from '../permissions';
import type { PersonOption } from '../workflows/StepEditor';

export interface VendorPageRule {
  id: string;
  vendor_id: string;
  page_kind: PageRuleKind;
  status: string;
  created_by: string;
  created_at: string;
}

export function VendorRules({
  vendorId,
  rules,
  people,
  onChanged,
}: {
  vendorId: string;
  rules: VendorPageRule[];
  people: PersonOption[];
  onChanged: () => Promise<void>;
}) {
  const toast = useToast();
  const [selectedKind, setSelectedKind] = useState<PageRuleKind | ''>('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const activeKinds = new Set(rules.map((r) => r.page_kind));
  const available = ALLOWED_RULE_KINDS.filter((k) => !activeKinds.has(k));
  const nameOf = (actor: string) => people.find((p) => p.value === actor)?.label ?? actor;

  async function addRule() {
    if (!selectedKind) return;
    setBusy(true);
    setError(null);
    try {
      await run('vendor.page_rule_add', { vendor_id: vendorId, page_kind: selectedKind });
      setSelectedKind('');
      await onChanged();
      toast({ body: `${RULE_KIND_LABEL[selectedKind]} rule added` });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  async function removeRule(rule: VendorPageRule) {
    setBusy(true);
    setError(null);
    try {
      await run('vendor.page_rule_retire', { rule_id: rule.id });
      await onChanged();
      toast({ body: `${RULE_KIND_LABEL[rule.page_kind]} rule removed` });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <VStack gap={4} maxWidth={640}>
      <Text type="supporting">
        Rules hide non-invoice pages when files from this vendor are read. A hidden page can always be shown again on the document.
      </Text>
      {error && <Banner status="error" title={error} />}
      <Card>
        <VStack gap={4}>
          {rules.length === 0 ? (
            <Text type="supporting">No page rules yet.</Text>
          ) : (
            <VStack gap={3}>
              {rules.map((rule) => (
                <HStack key={rule.id} gap={3} vAlign="center" hAlign="between" wrap="wrap">
                  <VStack gap={1}>
                    <Text>{RULE_KIND_SENTENCE[rule.page_kind] ?? `${rule.page_kind} pages are hidden on files from this vendor`}</Text>
                    <Text type="supporting">
                      Added by {nameOf(rule.created_by)} on {date(rule.created_at)}
                    </Text>
                  </VStack>
                  <Allowed command="vendor.page_rule_retire">
                    <Button
                      label="Remove"
                      aria-label={`Remove ${rule.page_kind} page rule`}
                      size="sm"
                      variant="ghost"
                      isDisabled={busy}
                      clickAction={() => removeRule(rule)}
                    />
                  </Allowed>
                </HStack>
              ))}
            </VStack>
          )}

          <Allowed command="vendor.page_rule_add">
            {available.length > 0 ? (
              <HStack gap={2} wrap="wrap" vAlign="end">
                <Selector
                  label="Page kind to hide"
                  placeholder="Choose a page kind"
                  value={selectedKind || undefined}
                  onChange={(v) => setSelectedKind(v as PageRuleKind)}
                  isDisabled={busy}
                  options={available.map((k) => ({ value: k, label: RULE_KIND_LABEL[k] }))}
                />
                <Button
                  label="Add rule"
                  variant="secondary"
                  isDisabled={busy || !selectedKind}
                  clickAction={addRule}
                />
              </HStack>
            ) : (
              <Text type="supporting">Every hideable page kind already has a rule for this vendor.</Text>
            )}
          </Allowed>
        </VStack>
      </Card>
    </VStack>
  );
}
