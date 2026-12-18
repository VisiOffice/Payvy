// The default workflow, edited here, and the vendors that don't follow it.
// A vendor's own workflow is edited on its page.
import { useCallback, useEffect, useState } from 'react';
import { useSearchParams } from 'react-router';
import { Tab, TabList } from '@astryxdesign/core/TabList';
import { RequestWorkflows } from '../requests/Builder';
import { Banner } from '@astryxdesign/core/Banner';
import { Heading } from '@astryxdesign/core/Heading';
import { Link } from '@astryxdesign/core/Link';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Table, type TableColumn } from '@astryxdesign/core/Table';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { Page } from '../Page';
import { useCan } from '../permissions';
import { RulesPanel } from './RulesSettings';
import { run } from '../api/client';
import type { Current } from '../workflow';
import { Builder, loadPeople } from '../workflows/Builder';
import type { PersonOption } from '../workflows/StepEditor';
import { WorkflowCell, type VendorSummary } from './Vendors';

const columns: TableColumn<VendorSummary>[] = [
  {
    key: 'name',
    header: 'Vendor',
    renderCell: (row) => <Link href={`/vendors/${row.id}#workflow`}>{row.name}</Link>,
  },
  { key: 'own_workflow', header: 'Workflow', renderCell: (row) => <WorkflowCell v={row} /> },
];

type WorkflowTab = 'bills' | 'rules' | 'groups' | 'requests';
const TABS: WorkflowTab[] = ['bills', 'rules', 'groups', 'requests'];

export function Workflows() {
  const can = useCan();
  const [params, setParams] = useSearchParams();
  const showRules = can('rule.list');
  // Old links (#rules) open the Rules tab.
  const asked = params.get('tab') ?? (window.location.hash === '#rules' ? 'rules' : 'bills');
  let tab: WorkflowTab = TABS.includes(asked as WorkflowTab) ? (asked as WorkflowTab) : 'bills';
  if (!showRules && (tab === 'rules' || tab === 'groups')) tab = 'bills';
  const tabs = (
    <TabList value={tab} onChange={v => setParams(v === 'bills' ? {} : { tab: v }, { replace: true })} hasDivider role="tablist">
      <Tab value="bills" label="Default workflow" panelId="workflows-bills" />
      {showRules && <Tab value="rules" label="Rules" panelId="workflows-rules" />}
      {showRules && <Tab value="groups" label="Vendor groups" panelId="workflows-groups" />}
      <Tab value="requests" label="Request workflows" panelId="workflows-requests" />
    </TabList>
  );
  if (tab === 'requests') return <RequestWorkflows tabs={tabs} />;
  return (
    <Page
      title="Workflows"
      description="The path each bill takes before it's paid. Every vendor follows the default unless it has its own, which you set on the vendor's page. A bill keeps the workflow it arrived under."
    >
      {tabs}
      <div role="tabpanel" id={`workflows-${tab}`}>
        {tab === 'bills' && <BillWorkflows />}
        {tab === 'rules' && (
          <VStack gap={4}>
            <Text type="supporting">
              Company-wide rules that add approvals, waits, holds, no-transfer handling or flags to
              every bill workflow. A rule only adds requirements: it never skips a step, a person's
              sign-off or a limit. A bill keeps the rules in force when it arrived.
            </Text>
            <RulesPanel section="rules" />
          </VStack>
        )}
        {tab === 'groups' && <RulesPanel section="groups" />}
      </div>
    </Page>
  );
}

function BillWorkflows() {
  const [base, setBase] = useState<Current | null>(null);
  const [people, setPeople] = useState<PersonOption[] | null>(null);
  const [exceptions, setExceptions] = useState<VendorSummary[] | null>(null);
  const [error, setError] = useState<string | null>(null);

  const loadBase = useCallback(async () => {
    setBase((await run<Current>('workflow.get', {})).result);
  }, []);

  useEffect(() => {
    Promise.all([
      loadBase(),
      loadPeople().then(setPeople),
      run<{ vendors: VendorSummary[] }>('vendor.list', {}).then((r) =>
        setExceptions(r.result.vendors.filter((v) => v.own_workflow || v.workflow_proposals > 0)),
      ),
    ]).catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, [loadBase]);

  return (
    <VStack gap={6}>
      {error && <Banner status="error" title="Couldn't load workflows" description={error} />}
      {!error && (!base || !people) && <Spinner label="Loading" />}

      {base && people && (
        <VStack gap={3}>
          <Builder current={base} people={people} onSaved={loadBase} />
        </VStack>
      )}

      {exceptions && (
        <VStack gap={3}>
          <Heading level={2}>Vendors that differ</Heading>
          {exceptions.length === 0 ? (
            <Text type="supporting">
              None: every vendor follows the default. To give one its own, open it from Vendors.
            </Text>
          ) : (
            <Table data={exceptions} columns={columns} idKey="id" hasHover />
          )}
        </VStack>
      )}

    </VStack>
  );
}
