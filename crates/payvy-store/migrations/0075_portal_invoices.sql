-- Vendor portal invoices (issue #180).
--
-- Due dates are a company setting, off by default. When on, the portal
-- shows the invoice's due date labeled "due". It is not a date the company
-- promised to pay.
--
-- A custom field is visible on a vendor's invoices only when a person marks
-- it so. Off by default. The value is display only: custom fields still
-- never drive a workflow, a match, or a payment.
--
-- Both columns sit on tables that already have forced row-level security.

ALTER TABLE portal_settings
    ADD COLUMN show_due_dates boolean NOT NULL DEFAULT false;

ALTER TABLE custom_field_defs
    ADD COLUMN vendor_visible boolean NOT NULL DEFAULT false;
