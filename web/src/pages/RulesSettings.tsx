// Settings › Workflows, Rules tab: company-wide CEL workflow rules, proposals with side-by-side
// human + mechanical readings and 90-day replay before Accept, "Describe a rule" MCP
// instructions and version history. Vendor groups tab: person-only vendor groups.
import { useCallback, useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CodeBlock } from '@astryxdesign/core/CodeBlock';
import { EmptyState } from '@astryxdesign/core/EmptyState';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Link } from '@astryxdesign/core/Link';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Tab, TabList } from '@astryxdesign/core/TabList';
import { Table, pixel, proportional, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { TextArea } from '@astryxdesign/core/TextArea';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { celLanguage, formatRule } from '../cel';
import { date, moneyIn } from '../money';
import { Allowed } from '../permissions';
import { billStatus } from '../status';

interface RuleAction {
  action: string;
  person?: string;
  role?: string;
  count?: number;
  date?: string;
  reason?: string;
}

interface RuleDef {
  name: string;
  description: string;
  when: string;
  then: RuleAction[];
}

interface RuleReading {
  name: string;
  description: string;
  when_cel: string;
  when_reading: string;
  then_readings: string[];
  mechanical_reading: string;
}

interface ReplayChange extends Record<string, unknown> {
  bill_id: string;
  vendor_id: string;
  vendor_name: string;
  invoice_number: string;
  amount_cents: number;
  currency: string;
  without_status: string;
  with_status: string;
  rule_cause?: { rule: string; action: string } | null;
  effects_added: string[];
}

interface ReplayReport {
  window_days: number;
  checked_bills: number;
  changed_count: number;
  would_wait_count: number;
  would_hold_count: number;
  would_require_approval_count: number;
  would_no_transfer_count: number;
  would_flag_count: number;
  would_pay_by_count: number;
  summary: string;
  changes: ReplayChange[];
}

interface ProposedGroupDef {
  name: string;
  description?: string | null;
}

interface ProposedGroupVendor {
  id: string;
  name: string;
}

interface ProposedGroupAdd {
  group: string;
  vendor_ids: string[];
  vendors: ProposedGroupVendor[];
}

interface ProposedGroups {
  define: ProposedGroupDef[];
  add: ProposedGroupAdd[];
}

interface RuleVersion {
  id: string;
  proposal_id?: string;
  version: number | null;
  base_version_id?: string | null;
  base_version?: number | null;
  base_rules?: RuleDef[];
  status: 'proposed' | 'active' | 'superseded' | 'accepted' | 'declined';
  reason: string | null;
  proposed_by: string;
  proposed_at: string;
  decided_by: string | null;
  decided_at: string | null;
  rules: RuleDef[];
  readings: RuleReading[];
  groups?: ProposedGroups | null;
  replay?: ReplayReport;
}

interface RuleListResult {
  active: RuleVersion | null;
  rule_set_version_id: string | null;
  version: number | null;
  rules: RuleDef[];
  readings: RuleReading[];
  proposals: RuleVersion[];
}

interface VendorGroupRow {
  id: string;
  name: string;
  description: string | null;
  created_by: string;
  created_at: string;
  retired_at: string | null;
  retired_by: string | null;
  vendor_count: number;
}

function formatActionCel(a: RuleAction): string {
  switch (a.action) {
    case 'require_approval':
      if (a.person) return `require_approval(person: ${JSON.stringify(a.person)})`;
      return `require_approval(role: ${JSON.stringify(a.role ?? 'approver')}, count: ${a.count ?? 1})`;
    case 'wait_until':
      return `wait_until(${a.date ?? ''})`;
    case 'pay_by':
      return `pay_by(${a.date ?? ''})`;
    case 'hold_for_person':
      return `hold_for_person(${JSON.stringify(a.reason ?? '')})`;
    case 'no_transfer':
      return `no_transfer(${JSON.stringify(a.reason ?? '')})`;
    case 'flag':
      return `flag(${JSON.stringify(a.reason ?? '')})`;
    default:
      return a.action;
  }
}

const replayColumns: TableColumn<ReplayChange>[] = [
  {
    key: 'invoice_number',
    header: 'Bill',
    width: proportional(2),
    renderCell: (row) => (
      <Link href={`/bills/${row.bill_id}`}>
        {row.vendor_name} · {row.invoice_number}
      </Link>
    ),
  },
  {
    key: 'amount_cents',
    header: 'Amount',
    width: pixel(120),
    align: 'end',
    renderCell: (row) => moneyIn(row.amount_cents, row.currency),
  },
  {
    key: 'without_status',
    header: 'Without proposal',
    width: pixel(150),
    renderCell: (row) => {
      const b = billStatus(row.without_status);
      return <Badge label={b.label} variant={b.variant} />;
    },
  },
  {
    key: 'with_status',
    header: 'With proposal',
    width: pixel(160),
    renderCell: (row) => {
      const b = billStatus(row.with_status);
      return <Badge label={b.label} variant={b.variant} />;
    },
  },
  {
    key: 'effects_added',
    header: 'Rule effect',
    width: proportional(3),
    renderCell: (row) => <Text type="supporting">{row.effects_added.join('; ') || '—'}</Text>,
  },
];

function RuleCards({ rules, readings }: { rules: RuleDef[]; readings: RuleReading[] }) {
  if (rules.length === 0) {
    return <Text type="supporting">No rules in this version (bills follow their workflow only).</Text>;
  }
  return (
    <VStack gap={3}>
      {rules.map((rule, idx) => {
        const reading = readings[idx];
        return (
          <Card key={rule.name}>
            <VStack gap={2}>
              <HStack gap={2} vAlign="center" wrap="wrap">
                <Text weight="semibold">{rule.name}</Text>
                <Badge label={`${rule.then.length} ${rule.then.length === 1 ? 'action' : 'actions'}`} variant="neutral" />
              </HStack>
              <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(240px, 1fr))', gap: 12 }}>
                <VStack gap={1}>
                  <Text type="supporting" weight="semibold">Proposer&apos;s description</Text>
                  <Text>{rule.description}</Text>
                </VStack>
                <VStack gap={1}>
                  <Text type="supporting" weight="semibold">Mechanical reading</Text>
                  <Text>{reading?.mechanical_reading ?? '—'}</Text>
                </VStack>
              </div>
              <VStack gap={1}>
                <Text type="supporting" weight="semibold">CEL</Text>
<CodeBlock
                  code={formatRule(rule.when, rule.then.map(formatActionCel))}
                  language={celLanguage}
                  hasLanguageLabel={false}
                  width="100%"
                  isWrapped
                />
              </VStack>
            </VStack>
          </Card>
        );
      })}
    </VStack>
  );
}

/** A proposal's rules, vendor group changes and 90-day replay as tabs; the replay summary stays visible. */
function ProposalBody({ proposal: p, rulesUnchanged }: { proposal: RuleVersion; rulesUnchanged: boolean }) {
  const groupCount = (p.groups?.define.length ?? 0) + (p.groups?.add.length ?? 0);
  const [tab, setTab] = useState<string>(rulesUnchanged && groupCount > 0 ? 'groups' : 'rules');
  const id = p.proposal_id ?? p.id;
  return (
    <VStack gap={3}>
      {p.replay && (
        <Banner
          status={p.replay.changed_count > 0 ? 'warning' : 'info'}
          title={p.replay.summary}
          description="Replay evaluates bills from the last 90 days without writing anything. Accepting applies only to bills created from now on."
        />
      )}
      <TabList value={tab} onChange={setTab} hasDivider role="tablist">
        <Tab value="rules" label={rulesUnchanged ? 'Rules (unchanged)' : `Rules (${p.rules.length})`} panelId={`proposal-${id}-rules`} />
        {groupCount > 0 && <Tab value="groups" label={`Vendor groups (${groupCount})`} panelId={`proposal-${id}-groups`} />}
        {p.replay && <Tab value="replay" label={`Replay (${p.replay.changed_count})`} panelId={`proposal-${id}-replay`} />}
      </TabList>
      <div role="tabpanel" id={`proposal-${id}-${tab}`}>
        {tab === 'rules' &&
          (rulesUnchanged ? (
            <Text type="supporting">
              Rules unchanged — accepting applies these vendor group changes without creating a new rule version.
            </Text>
          ) : (
            <RuleCards rules={p.rules} readings={p.readings} />
          ))}
        {tab === 'groups' && <ProposedGroupsSection groups={p.groups} />}
        {tab === 'replay' && p.replay && (
          p.replay.changes.length > 0 ? (
            <Table data={p.replay.changes} columns={replayColumns} idKey="bill_id" density="compact" />
          ) : (
            <Text type="supporting">No bill from the last 90 days would have been treated differently.</Text>
          )
        )}
      </div>
    </VStack>
  );
}

function ProposedGroupsSection({ groups }: { groups?: ProposedGroups | null }) {
  if (!groups || (groups.define.length === 0 && groups.add.length === 0)) {
    return null;
  }
  return (
    <Card>
      <VStack gap={3}>
        <Text weight="semibold">Proposed vendor groups</Text>
        {groups.define.length > 0 && (
          <VStack gap={2}>
            <Text type="supporting" weight="semibold">Define groups</Text>
            {groups.define.map((g) => (
              <HStack key={g.name} gap={2} vAlign="center" wrap="wrap">
                <Badge label={g.name} variant="info" />
                <Text type="supporting">{g.description ?? 'New vendor group'}</Text>
              </HStack>
            ))}
          </VStack>
        )}
        {groups.add.length > 0 && (
          <VStack gap={2}>
            <Text type="supporting" weight="semibold">Add vendors to groups</Text>
            {groups.add.map((a) => (
              <HStack key={a.group} gap={2} vAlign="center" wrap="wrap">
                <Badge label={a.group} variant="info" />
                <Text>
                  {a.vendors.map((v, idx) => (
                    <span key={v.id}>
                      {idx > 0 ? ', ' : ''}
                      <Link href={`/vendors/${v.id}`}>{v.name}</Link>
                    </span>
                  ))}
                </Text>
              </HStack>
            ))}
          </VStack>
        )}
      </VStack>
    </Card>
  );
}

const STATUS_BADGE: Record<RuleVersion['status'], { label: string; variant: 'success' | 'warning' | 'neutral' | 'error' }> = {
  active: { label: 'Active', variant: 'success' },
  proposed: { label: 'Proposed', variant: 'warning' },
  superseded: { label: 'Superseded', variant: 'neutral' },
  accepted: { label: 'Accepted', variant: 'success' },
  declined: { label: 'Declined', variant: 'error' },
};

export function RulesPanel({ section }: { section: 'rules' | 'groups' }) {
  const toast = useToast();
  const [data, setData] = useState<RuleListResult | null>(null);
  const [history, setHistory] = useState<RuleVersion[] | null>(null);
  const [groups, setGroups] = useState<VendorGroupRow[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);

  // "Describe a rule" helper (generates an MCP prompt; never writes directly).
  const [draftWords, setDraftWords] = useState('');
  const [describing, setDescribing] = useState<boolean | null>(null);

  // Vendor group form
  const [groupName, setGroupName] = useState('');
  const [groupDesc, setGroupDesc] = useState('');
  const [groupBusy, setGroupBusy] = useState(false);
  const [groupError, setGroupError] = useState<string | null>(null);
  const [expandedVersion, setExpandedVersion] = useState<string | null>(null);
  const [showHistory, setShowHistory] = useState(false);

  const load = useCallback(async () => {
    try {
      const [rulesRes, histRes, grpRes] = await Promise.all([
        run<RuleListResult>('rule.list', {}),
        run<{ versions: RuleVersion[] }>('rule.history', { limit: 50 }),
        run<{ groups: VendorGroupRow[] }>('vendor_group.list', { include_retired: true }),
      ]);
      setData(rulesRes.result);
      setHistory(histRes.result.versions);
      setGroups(grpRes.result.groups);
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);


  async function decide(proposalId: string, accept: boolean, rulesUnchanged = false) {
    setBusyId(proposalId);
    try {
      await run(accept ? 'rule.accept' : 'rule.decline', { proposal_id: proposalId });
      toast({
        body: accept
          ? rulesUnchanged
            ? 'Proposal accepted. Vendor group changes applied.'
            : 'Rule set accepted. New bills from now on follow this version.'
          : 'Rule proposal declined.',
      });
      await load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setBusyId(null);
    }
  }

  async function defineGroup() {
    setGroupBusy(true);
    setGroupError(null);
    try {
      await run('vendor_group.define', {
        name: groupName.trim(),
        ...(groupDesc.trim() ? { description: groupDesc.trim() } : {}),
      });
      toast({ body: `Vendor group "${groupName.trim()}" defined` });
      setGroupName('');
      setGroupDesc('');
      await load();
    } catch (e) {
      setGroupError(e instanceof Error ? e.message : String(e));
    } finally {
      setGroupBusy(false);
    }
  }

  async function retireGroup(name: string) {
    setGroupBusy(true);
    setGroupError(null);
    try {
      await run('vendor_group.retire', { name });
      toast({ body: `Vendor group "${name}" retired` });
      await load();
    } catch (e) {
      setGroupError(e instanceof Error ? e.message : String(e));
    } finally {
      setGroupBusy(false);
    }
  }

  const mcpUrl = `${window.location.origin}/mcp`;
  const mcpPrompt = draftWords.trim()
    ? `Connect to Payvy MCP (${mcpUrl}), inspect the current rules with rule.list and vendor groups with vendor_group.list, then propose an updated rule set via rule.propose (including any new vendor groups or member additions in groups if needed) for:\n\n"${draftWords.trim()}"\n\nKeep all existing rules I didn't ask to change, include a clear human description, and show me the 90-day replay so I can review and accept it in Settings › Workflows.`
    : '';

  const liveGroups = (groups ?? []).filter((g) => !g.retired_at);
  const retiredGroups = (groups ?? []).filter((g) => !!g.retired_at);
  // Open by default only when there are no active rules and no proposals; otherwise behind the button.
  const describeOpen = describing ?? (!!data && data.rules.length === 0 && data.proposals.length === 0);

  return (
      <VStack gap={6}>
        {error && <Banner status="error" title="Couldn't load workflow rules" description={error} />}
        {!error && (!data || !history || !groups) && <Spinner label="Loading" />}

        {section === 'rules' && (
        <>
        <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
          <Text type="supporting">
            Rules add requirements to every new bill. An agent proposes them over MCP; an Admin accepts here.
          </Text>
          <Button
            label={describeOpen ? 'Close' : 'Describe a rule'}
            variant={describeOpen ? 'secondary' : 'primary'}
            size="sm"
            clickAction={() => setDescribing(!describeOpen)}
          />
        </HStack>
        {describeOpen && (
        <VStack gap={3} maxWidth={760}>
          <Card>
            <VStack gap={3}>
              <Text type="supporting">
                Describe the rule in plain words, then ask your agent over MCP to draft the CEL and call{' '}
                <code>rule.propose</code>. Payvy validates the CEL against its typed fact schema, runs a 90-day replay,
                and waits here for a person Admin to accept.
              </Text>
              <TextArea
                label="What should this rule do?"
                value={draftWords}
                onChange={setDraftWords}
                placeholder="e.g. Hold bills over $5,000 for a person, or wait until 2 days before the job starts for subcontractor vendors"
              />
              {mcpPrompt && (
                <VStack gap={2}>
                  <Text weight="semibold">Ask your agent over MCP</Text>
                  <pre style={{ margin: 0, padding: '10px 12px', borderRadius: 6, background: 'var(--ax-color-bg-subtle, rgba(128,128,128,0.08))', whiteSpace: 'pre-wrap', fontSize: 12 }}>
                    <code>{mcpPrompt}</code>
                  </pre>
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Button
                      label="Copy prompt"
                      variant="secondary"
                      size="sm"
                      clickAction={async () => {
                        await navigator.clipboard?.writeText(mcpPrompt);
                        toast({ body: 'Prompt copied for your MCP agent' });
                      }}
                    />
                    <Text type="supporting">
                      MCP endpoint: <code>{mcpUrl}</code> ·{' '}
                      <Link href="/settings/agents">Manage agent connections</Link>
                    </Text>
                  </HStack>
                </VStack>
              )}
              {!mcpPrompt && (
                <Text type="supporting">
                  Connect an agent at <code>{mcpUrl}</code> (<Link href="/settings/agents">Settings › Agents</Link>).
                  Nothing in the web app writes rules outside <code>rule.propose</code> and <code>rule.accept</code>.
                </Text>
              )}
            </VStack>
          </Card>
        </VStack>
        )}

        {data && data.proposals.length > 0 && (
          <VStack gap={3}>
            <Heading level={3}>Proposed changes</Heading>
            {data.proposals.map((p) => {
              const pid = p.proposal_id ?? p.id;
              const baseRules = p.base_rules ?? data.rules;
              const rulesUnchanged = JSON.stringify(p.rules) === JSON.stringify(baseRules);
              const isStale = (p.base_version_id ?? null) !== (data.rule_set_version_id ?? null);
              const staleDescription =
                p.base_version != null
                  ? `This proposal was made against version ${p.base_version}; ${data.version != null ? `version ${data.version}` : 'a different version'} is now active. Decline it and ask for a new proposal.`
                  : `This proposal was made against no active version; ${data.version != null ? `version ${data.version}` : 'a newer version'} is now active. Decline it and ask for a new proposal.`;
              return (
                <Card key={pid}>
                  <VStack gap={4}>
                    <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Badge label="Proposed" variant="warning" />
                        <Text weight="semibold">
                          Proposed by {p.proposed_by} on {date(p.proposed_at)}
                        </Text>
                      </HStack>
                      <HStack gap={2}>
                        <Allowed command="rule.accept">
                          <Button
                            label="Accept"
                            variant="primary"
                            isDisabled={busyId === pid || isStale}
                            clickAction={() => decide(pid, true, rulesUnchanged)}
                          />
                        </Allowed>
                        <Allowed command="rule.decline">
                          <Button
                            label="Decline"
                            variant="secondary"
                            isDisabled={busyId === pid}
                            clickAction={() => decide(pid, false, rulesUnchanged)}
                          />
                        </Allowed>
                      </HStack>
                    </HStack>

                    {isStale && (
                      <Banner
                        status="warning"
                        title="This proposal is out of date"
                        description={staleDescription}
                      />
                    )}

                    {p.reason && <Text type="supporting">Reason: {p.reason}</Text>}

                    <ProposalBody proposal={p} rulesUnchanged={rulesUnchanged} />
                  </VStack>
                </Card>
              );
            })}
          </VStack>
        )}

        {data && (
          <VStack gap={3}>
            <HStack gap={2} vAlign="center" wrap="wrap">
              <Heading level={3}>Active rules</Heading>
              {data.active && (
                <Badge
                  label={`Version ${data.active.version}`}
                  variant="success"
                />
              )}
            </HStack>
            {data.active && (
              <Text type="supporting">
                Accepted by {data.active.decided_by ?? '—'}
                {data.active.decided_at ? ` on ${date(data.active.decided_at)}` : ''}.
              </Text>
            )}
            {data.rules.length === 0 ? (
              <EmptyState
                title="No active workflow rules"
                description="Use Describe a rule above and ask your connected agent over MCP to propose it. Once accepted, new bills pin and follow that version."
              />
            ) : (
              <RuleCards rules={data.rules} readings={data.readings} />
            )}
          </VStack>
        )}

        </>
        )}

        {section === 'groups' && groups && (
          <VStack gap={3} maxWidth={760}>
            <Card>
              <VStack gap={4}>
                <Text type="supporting">
                  Groups are a person-only vendor attribute that rules may read (for example{' '}
                  <code>&quot;subcontractor&quot; in vendor.groups</code>). Groups are never deleted or renamed (max 50 live).
                </Text>
                {liveGroups.length === 0 ? (
                  <Text type="supporting">No live vendor groups yet.</Text>
                ) : (
                  <VStack gap={2}>
                    {liveGroups.map((g) => (
                      <HStack key={g.id} gap={2} hAlign="between" vAlign="center" wrap="wrap">
                        <VStack gap={0}>
                          <HStack gap={2} vAlign="center">
                            <Badge label={g.name} variant="info" />
                            <Text type="supporting">
                              {g.vendor_count} {g.vendor_count === 1 ? 'vendor' : 'vendors'}
                            </Text>
                          </HStack>
                          {g.description && <Text type="supporting">{g.description}</Text>}
                        </VStack>
                        <Allowed command="vendor_group.retire">
                          <Button
                            label="Retire"
                            aria-label={`Retire group ${g.name}`}
                            variant="ghost"
                            size="sm"
                            isDisabled={groupBusy}
                            clickAction={() => retireGroup(g.name)}
                          />
                        </Allowed>
                      </HStack>
                    ))}
                  </VStack>
                )}

                <Allowed command="vendor_group.define">
                  <HStack gap={2} wrap="wrap" vAlign="end">
                    <TextInput
                      label="Group name"
                      value={groupName}
                      onChange={setGroupName}
                      placeholder="e.g. subcontractor"
                      isDisabled={groupBusy}
                    />
                    <TextInput
                      label="Description"
                      value={groupDesc}
                      onChange={setGroupDesc}
                      placeholder="Optional"
                      isDisabled={groupBusy}
                    />
                    <Button
                      label="Define group"
                      variant="secondary"
                      isDisabled={groupBusy || !groupName.trim()}
                      clickAction={defineGroup}
                    />
                  </HStack>
                </Allowed>

                {groupError && <Banner status="error" title={groupError} />}

                {retiredGroups.length > 0 && (
                  <VStack gap={1}>
                    <Text type="supporting" weight="semibold">Retired groups</Text>
                    <HStack gap={2} wrap="wrap">
                      {retiredGroups.map((g) => (
                        <Badge key={g.id} label={`${g.name} (retired)`} variant="neutral" />
                      ))}
                    </HStack>
                  </VStack>
                )}
              </VStack>
            </Card>
          </VStack>
        )}

        {section === 'rules' && history && history.length > 0 && (
          <VStack gap={3}>
            <HStack gap={2} vAlign="center" wrap="wrap">
              <Heading level={3}>Version history</Heading>
              <Button
                label={showHistory ? 'Hide' : `Show ${history.length} ${history.length === 1 ? 'version' : 'versions'}`}
                variant="ghost"
                size="sm"
                clickAction={() => setShowHistory(!showHistory)}
              />
            </HStack>
            {showHistory && (
            <VStack gap={2}>
              {history.map((v) => {
                const sb = STATUS_BADGE[v.status];
                const isExpanded = expandedVersion === v.id;
                return (
                  <Card key={v.id}>
                    <VStack gap={2}>
                      <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                        <HStack gap={2} vAlign="center" wrap="wrap">
                          <Badge label={sb.label} variant={sb.variant} />
                          <Text weight="semibold">
                            {v.version
                              ? `Version ${v.version}`
                              : v.status === 'accepted'
                                ? 'Group changes'
                                : 'Unversioned proposal'}
                          </Text>
                          <Text type="supporting">
                            · {v.rules.length} {v.rules.length === 1 ? 'rule' : 'rules'} · proposed by {v.proposed_by} on {date(v.proposed_at)}
                            {v.decided_by ? ` · ${v.status} by ${v.decided_by}` : ''}
                          </Text>
                        </HStack>
                        <Button
                          label={isExpanded ? 'Hide details' : 'Show details'}
                          variant="ghost"
                          size="sm"
                          clickAction={() => setExpandedVersion(isExpanded ? null : v.id)}
                        />
                      </HStack>
                      {v.reason && <Text type="supporting">{v.reason}</Text>}
                      {isExpanded && (
                        <VStack gap={3}>
                          <ProposedGroupsSection groups={v.groups} />
                          <RuleCards rules={v.rules} readings={v.readings} />
                        </VStack>
                      )}
                    </VStack>
                  </Card>
                );
              })}
            </VStack>
            )}
          </VStack>
        )}
      </VStack>
  );
}
