ALTER TABLE vendor_credit_applications ADD COLUMN request_id uuid;
CREATE UNIQUE INDEX vendor_credit_application_request
    ON vendor_credit_applications (org_id, request_id)
    WHERE request_id IS NOT NULL;
