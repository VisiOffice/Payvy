-- Open bills by due date, and paid bills by settlement date.
-- The final UUID orders bills that share a date, including undated bills.
CREATE INDEX bills_state_due ON bills (org_id, state, due_date ASC NULLS LAST, id);
CREATE INDEX bills_state_paid ON bills (org_id, state, paid_on DESC NULLS LAST, id);
