-- Vendor portal payments (issue #181).
--
-- Numbered 0078 because 0076 and 0077 are the Airwallex beneficiary-write
-- and webhook migrations.
--
-- A company may print the portal address in the footer of a remittance
-- email, as text and not as a link. Off by default. The email still
-- carries no account digits, no attachment, and nothing to click.
-- The column sits on portal_settings, which already has forced row-level
-- security.

ALTER TABLE portal_settings
    ADD COLUMN show_address_on_remittances boolean NOT NULL DEFAULT false;
