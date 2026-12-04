// A proposed request workflow, shown for review: its sections and
// fields, approval steps, and completion settings. Shared by Waiting
// on you and Settings › Workflows › Request workflows.
import { Badge } from '@astryxdesign/core/Badge';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { describe, type Definition, type RequestWorkflow } from './model';

export interface RequestProposal {
  id: string;
  family_id: string | null;
  status: string;
  name: string;
  description: string;
  outcome: 'new_vendor' | 'existing_vendor';
  definition: Definition;
  reason: string | null;
  proposed_by: string;
  proposed_at: string;
  decided_by?: string | null;
  decline_reason?: string | null;
  created_workflow_id?: string | null;
}

export interface RequestProposalItem {
  proposal: RequestProposal;
  current: RequestWorkflow | null;
}

const FIELD_TYPE_LABEL: Record<string, string> = {
  text: 'Short text', long_text: 'Long text', money: 'Amount', number: 'Number',
  single_select: 'Choice', yes_no: 'Yes / no', date: 'Date', person: 'Person',
  file: 'File upload', notice: 'Notice',
};

export function ProposalSummary({ definition, name }: { definition: Definition; name: (a: string) => string }) {
  const sections = definition.sections ?? [];
  const fields = sections.flatMap((s) => s.fields);
  return (
    <VStack gap={2}>
      {sections.map((s) => (
        <VStack key={s.id} gap={1}>
          <Text weight="semibold">{s.title}</Text>
          {s.fields.map((f) => (
            <Text key={f.id} type="supporting">
              {f.label} · {FIELD_TYPE_LABEL[f.type] ?? f.type}
              {f.required ? ' · required' : ''}
              {f.show_when ? ` · shown when ${f.show_when.field} ${f.show_when.op} ${JSON.stringify(f.show_when.value)}` : ''}
            </Text>
          ))}
        </VStack>
      ))}
      {sections.length === 0 && <Text type="supporting">No custom sections; the standard questions only.</Text>}
      <VStack gap={1}>
        <Text weight="semibold">Approval steps</Text>
        {definition.steps.map((s) => (
          <Text key={s.id} type="supporting">{s.label} — {describe(s, name)}</Text>
        ))}
      </VStack>
      <Text type="supporting">
        Completion: {definition.complete?.mode === 'auto' ? 'automatic when approved' : 'a person completes it'}
        {definition.complete?.require_w9 ? ' · a W-9 is required' : ''}
        {definition.require_amount ? ' · an expected amount is required' : ''}
        {' · '}{fields.length} custom {fields.length === 1 ? 'field' : 'fields'}
      </Text>
    </VStack>
  );
}

export function ProposalHeadline({ item }: { item: RequestProposalItem }) {
  return (
    <>
      <Badge
        label={item.current ? `Update to ${item.current.name} (v${item.current.version})` : 'New request workflow'}
        variant={item.current ? 'info' : 'success'}
      />
    </>
  );
}
