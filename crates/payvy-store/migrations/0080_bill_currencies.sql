-- Bills in other currencies (#215): a bill carries its ISO 4217 currency
-- and its amounts are integer minor units for that currency (JPY has 0
-- decimals, KWD has 3). Existing rows are USD. No FX is built: amounts in
-- different currencies are never added or compared.

ALTER TABLE bills
    ADD COLUMN currency text NOT NULL DEFAULT 'USD'
        CHECK (currency ~ '^[A-Z]{3}$');

ALTER TABLE bill_arrivals
    ADD COLUMN currency text NOT NULL DEFAULT 'USD'
        CHECK (currency ~ '^[A-Z]{3}$');

ALTER TABLE vendor_credits
    ADD COLUMN currency text NOT NULL DEFAULT 'USD'
        CHECK (currency ~ '^[A-Z]{3}$');

-- Purchase orders may now be in another currency; matching only ever
-- compares a bill with purchase orders in the same currency.
ALTER TABLE purchase_orders DROP CONSTRAINT purchase_orders_currency_check;
ALTER TABLE purchase_orders
    ADD CONSTRAINT purchase_orders_currency_check
        CHECK (currency ~ '^[A-Z]{3}$');
