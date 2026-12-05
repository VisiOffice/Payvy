-- The caller seeds numbered invoices for one vendor in an isolated company.
-- Keep the same proportions at 10, 500 and 3,000 candidates.
CREATE TEMP VIEW sample AS
SELECT b.*, substring(invoice_number from 6)::int AS n FROM bills b;
INSERT INTO workflows (id,org_id,vendor_id,definition,status,proposed_by)
SELECT gen_random_uuid(),org_id,vendor_id,
 '{"steps":[{"id":"approve","type":"approve"},{"id":"pay","type":"pay","release":"auto"}]}','active','fixture'
FROM sample LIMIT 1;
UPDATE bills SET workflow_id=(SELECT id FROM workflows) WHERE substring(invoice_number from 6)::int % 2=0;
INSERT INTO approvals (id,org_id,bill_id,step_id,actor)
SELECT gen_random_uuid(),org_id,id,'approve','reviewer' FROM sample WHERE n%4=0;
INSERT INTO bill_disputes (id,org_id,bill_id,disputed_cents,reason,status,opened_by,opened_at)
SELECT gen_random_uuid(),org_id,id,10,'Freight','open','reviewer',now() FROM sample WHERE n%9=0;
INSERT INTO bill_arrivals (id,org_id,bill_id,amount_cents,invoice_number,received_by,received_at)
SELECT gen_random_uuid(),org_id,id,amount_cents,invoice_number,'intake',received_at FROM sample;
INSERT INTO purchase_orders (id,org_id,vendor_id,po_number,status,created_by,created_at,updated_at)
SELECT gen_random_uuid(),org_id,vendor_id,'Volume PO','active','reviewer',now(),now() FROM sample LIMIT 1;
INSERT INTO po_revisions (id,org_id,po_id,revision,authorized_cents,allowance_cents,created_by,created_at)
SELECT gen_random_uuid(),org_id,id,1,5000000,0,'reviewer',now() FROM purchase_orders;
INSERT INTO po_allocations (id,org_id,bill_id,po_id,revision_id,amount_cents,state,source_actor,created_at)
SELECT gen_random_uuid(),b.org_id,b.id,r.po_id,r.id,b.amount_cents,'reserved','reviewer',now()
FROM sample b CROSS JOIN po_revisions r WHERE n%5=0;
INSERT INTO bank_connections (id,org_id,provider,environment,mode,account_id,account_name,token_sealed,created_at,created_by)
SELECT gen_random_uuid(),org_id,'mercury','sandbox','request','fixture','Fixture','','now','reviewer' FROM sample LIMIT 1;
INSERT INTO vendor_payees (id,org_id,vendor_id,connection_id,recipient_id,recipient_name,method,destination,status,proposed_by,created_at)
SELECT gen_random_uuid(),b.org_id,b.vendor_id,c.id,'fixture','Fixture','ach','1234','active','reviewer',now()
FROM sample b CROSS JOIN bank_connections c LIMIT 1;
UPDATE bills SET released_at=received_at, released_by='reviewer' WHERE substring(invoice_number from 6)::int%7=1 AND workflow_id IS NULL;
INSERT INTO payments (id,org_id,bill_id,connection_id,payee_id,amount_cents,method,idempotency_key,status,created_at,created_by,updated_at,checked_at)
SELECT gen_random_uuid(),b.org_id,b.id,p.connection_id,p.id,b.amount_cents,'ach',b.id::text,'pending',now(),'reviewer',now(),now()
FROM sample b CROSS JOIN vendor_payees p WHERE b.released_at IS NOT NULL AND n%3=1;
INSERT INTO po_company_settings (org_id,enabled,updated_at,updated_by)
SELECT org_id,true,now(),'reviewer' FROM sample LIMIT 1;
