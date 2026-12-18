# Self-Hosted Accounting Ledger Setup Guide

This guide covers configuring accounting ledger integrations on a self-hosted Payvy server:

1. **QuickBooks Online** (Intuit Developer OAuth 2.0)
2. **Xero** (Xero Developer OAuth 2.0 with `S256` PKCE)
3. **Open Accounting HTTP Protocol (`open_http`)** with a minimal reference bridge
4. **Scheduled catalog sync & drift warnings**

Payvy never moves money through a ledger integration: payments are initiated through your company's bank and recorded in your books.

---

## 1. Prerequisites

Every ledger provider requires `PAYVY_SECRETS_KEY` so API keys and OAuth tokens are sealed in Postgres before storage and never returned by any command, event, or log:

```sh
# Generate a 32-byte hex key once and keep it in your secret manager
openssl rand -hex 32
```

Set on the Payvy server:

```env
PAYVY_SECRETS_KEY=<64-hex-character-key>
PAYVY_PUBLIC_URL=https://payvy.example.com
```

All OAuth client IDs and client secrets are **server-only** environment variables (never expose them as `VITE_*` browser variables).

---

## 2. QuickBooks Online (Intuit Developer)

### Create the Intuit app

1. Sign in to the [Intuit Developer Portal](https://developer.intuit.com/) and open **Dashboard → Create an app**.
2. Select **QuickBooks Online and Payments**.
3. Under **Select scopes**, enable **Accounting** (`com.intuit.quickbooks.accounting`). Do not enable Payments scopes — Payvy never initiates payments through Intuit.
4. Open **Keys & credentials** (start with **Development / Sandbox** keys while testing, then switch to **Production** keys when ready).
5. Under **Redirect URIs**, add the exact Payvy ledger settings URL:
   - Production: `https://payvy.example.com/settings/ledger`
   - Local development: `http://127.0.0.1:5173/settings/ledger` (or `http://127.0.0.1:7430/settings/ledger` when serving the built web app from `payvy`)

### Configure environment variables

```env
PAYVY_SECRETS_KEY=<64-hex-chars>
PAYVY_QBO_CLIENT_ID=<intuit-client-id>
PAYVY_QBO_CLIENT_SECRET=<intuit-client-secret>
PAYVY_QBO_REDIRECT_URI=https://payvy.example.com/settings/ledger
PAYVY_QBO_ENVIRONMENT=sandbox   # change to "production" with Production keys
```

### Connect & verify

1. Restart Payvy. **QuickBooks Online** now appears as a connectable provider in **Settings → Ledger**.
2. As an **Admin** (person only), click **Connect QuickBooks Online**, approve access in Intuit's consent screen, review the discovered company, and confirm activation.
3. Payvy automatically runs `ledger.sync` to pull accounts, closing date, vendors, classes, and departments (`minorversion=75`), then lets you map your AP account, default expense account, bank/credit-card payment accounts, and vendor links.

> **Sandbox vs. Production:** Intuit issues separate client credentials and realm IDs for Sandbox and Production. Payvy includes `environment` (`sandbox` vs. `production`) in its same-books check, so connecting Production never overwrites a Sandbox connection in place or inherits Sandbox links.

---

## 3. Xero (Xero Developer)

### Create the Xero app

1. Sign in to the [Xero Developer Portal](https://developer.xero.com/app/manage) and click **New app**.
2. Choose **Web app** (Authorization Code grant; Payvy automatically sends `S256` PKCE).
3. Enter your **Company or application URL** (`https://payvy.example.com`).
4. Under **Redirect URI**, add the exact Payvy ledger settings URL:
   - Production: `https://payvy.example.com/settings/ledger`
   - Local development: `http://127.0.0.1:5173/settings/ledger`
5. Open **Configuration** and click **Generate a secret** to obtain your Client ID and Client Secret.

### Required scopes

Payvy requests these scopes automatically during `ledger.authorize`:

- `offline_access` (rotating refresh tokens)
- `accounting.transactions` (bills, payments, credit notes, voids)
- `accounting.contacts.read` (supplier catalog sync)
- `accounting.settings.read` (accounts, lock dates, base currency, tracking categories)
- `accounting.attachments` (native PDF invoice attachments)

### Configure environment variables

```env
PAYVY_SECRETS_KEY=<64-hex-chars>
PAYVY_XERO_CLIENT_ID=<xero-client-id>
PAYVY_XERO_CLIENT_SECRET=<xero-client-secret>
PAYVY_XERO_REDIRECT_URI=https://payvy.example.com/settings/ledger
```

### Connect & verify

1. Restart Payvy. **Xero** now appears in **Settings → Ledger**.
2. As an **Admin**, click **Connect Xero**. If your Xero login has access to multiple organisations, Payvy lists them after the callback so you can pick the exact organisation to activate.
3. Payvy runs `ledger.sync` to read `Organisation` (base currency and lock dates), `Accounts` (including `EnablePaymentsToAccount` bank/clearing accounts), archived and active supplier `Contacts`, and `TrackingCategories`.
4. Note Xero's tenant rate limits (60 requests/min, 5,000/day, 5 concurrent). If you enable scheduled catalog sync (below), pick an interval such as 6 hours (`21600`) rather than a few minutes.

---

## 4. Open Accounting HTTP Protocol (`open_http`)

Any ERP, accounting database, or custom bridge (Sage, Odoo, ERPNext, NetSuite, Beancount, hledger, etc.) can plug into Payvy over HTTPS without compiling Rust by implementing the versioned [Open Accounting HTTP Protocol (`v1`)](open-accounting-protocol.md).

No server-wide OAuth env vars are required — an Admin selects **Open HTTP Ledger** in **Settings → Ledger** (or runs `ledger.connect` with `provider: "open_http"`), enters the HTTPS origin, entity ID, and bearer API key, and Payvy probes `GET /v1/capabilities` on `ledger.sync`.

### Minimal Reference Bridge (Python 3 stdlib)

The standalone script below implements the core `v1` endpoints (`GET /v1/capabilities`, cursor-paginated `GET /v1/catalog/*`, idempotent `PUT /v1/bills/{key}`, `PUT /v1/payments/{key}`, and `POST /v1/{bills,payments}/{id}/void`) with zero third-party dependencies. Place it behind HTTPS (e.g. Caddy, nginx, or Cloudflare Tunnel) in production; in Payvy debug builds you can test directly against `http://127.0.0.1:8787`.

```python
#!/usr/bin/env python3
"""Minimal Open Accounting HTTP Protocol v1 reference bridge (Python 3 stdlib)."""

import hmac
import json
import os
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import parse_qs, urlparse

TOKEN = os.environ.get("BRIDGE_TOKEN", "").strip()
if not TOKEN:
    sys.exit("BRIDGE_TOKEN must be set to a strong secret before starting the bridge")
ENTITY = os.environ.get("BRIDGE_ENTITY", "acme-us")

ACCOUNTS = [
    {"id": "1000", "number": "1000", "name": "Operating Bank", "account_type": "asset", "sub_type": "bank", "active": True},
    {"id": "2000", "number": "2000", "name": "Accounts Payable", "account_type": "liability", "active": True},
    {"id": "6100", "number": "6100", "name": "Operating Expense", "account_type": "expense", "active": True},
]
PERIODS = [
    {"id": "2026-01", "name": "Jan 2026", "start_date": "2026-01-01", "end_date": "2026-01-31", "status": "open"},
]
VENDORS = [
    {"id": "vend_1", "name": "Acme Supply", "archived": False, "default_expense_account_id": "6100"},
]

BILLS = {}     # external_key -> {"id": str, "body": dict, "status": str}
PAYMENTS = {}  # external_key -> {"id": str, "body": dict, "status": str}


def paginate(rows, query):
    limit = min(int(query.get("limit", ["100"])[0]), 100)
    after = query.get("after", [None])[0]
    ordered = sorted(rows, key=lambda r: str(r["id"]))
    if after is not None:
        ordered = [r for r in ordered if str(r["id"]) > after]
    page = ordered[:limit]
    return {"data": page, "page": {"has_more": len(ordered) > limit}}


class BridgeHandler(BaseHTTPRequestHandler):
    def _send(self, status, payload):
        raw = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def _authorized(self):
        auth = self.headers.get("Authorization") or ""
        if not hmac.compare_digest(auth, f"Bearer {TOKEN}"):
            self._send(401, {"error": {"code": "UNAUTHORIZED"}})
            return False
        entity = self.headers.get("X-Ledger-Entity-Id") or ""
        if not hmac.compare_digest(entity, ENTITY):
            self._send(403, {"error": {"code": "NEEDS_AUTH"}})
            return False
        return True

    def _read_json(self):
        length = int(self.headers.get("Content-Length", "0"))
        return json.loads(self.rfile.read(length) or b"{}")

    def do_GET(self):
        if not self._authorized():
            return
        parsed = urlparse(self.path)
        q = parse_qs(parsed.query)
        if parsed.path == "/v1/capabilities":
            return self._send(200, {
                "data": {
                    "protocol_version": 1,
                    "entity_name": "Acme Reference Bridge",
                    "currency": "USD",
                    "features": {
                        "ap_account": True,
                        "credit_adjustments": False,
                        "attachments": False,
                        "document_link": False,
                        "bank_reference": False,
                        "void_bill": "void",
                        "void_payment": "void",
                        "max_segments_per_line": None,
                    },
                }
            })
        if parsed.path == "/v1/catalog/accounts":
            return self._send(200, paginate(ACCOUNTS, q))
        if parsed.path == "/v1/catalog/periods":
            out = paginate(PERIODS, q)
            out["currency"] = "USD"
            return self._send(200, out)
        if parsed.path == "/v1/catalog/vendors":
            return self._send(200, paginate(VENDORS, q))
        if parsed.path == "/v1/catalog/segments":
            return self._send(200, {"segmentation_enabled": False, "data": [], "page": {"has_more": False}})
        self._send(404, {"error": {"code": "CONFLICT"}})

    def do_PUT(self):
        if not self._authorized():
            return
        path = urlparse(self.path).path
        body = self._read_json()
        for prefix, store, id_prefix, ok_status in [
            ("/v1/bills/", BILLS, "bill", "posted"),
            ("/v1/payments/", PAYMENTS, "pmt", "confirmed"),
        ]:
            if path.startswith(prefix):
                key = path[len(prefix):]
                existing = store.get(key)
                if existing:
                    if existing["body"] != body:
                        return self._send(409, {"error": {"code": "CONFLICT"}})
                    return self._send(200, {"data": {"id": existing["id"], "external_key": key, "status": existing["status"]}})
                rec_id = f"{id_prefix}_{len(store) + 1}"
                store[key] = {"id": rec_id, "body": body, "status": ok_status}
                return self._send(201, {"data": {"id": rec_id, "external_key": key, "status": ok_status}})
        self._send(404, {"error": {"code": "NOT_SUPPORTED"}})

    def do_POST(self):
        if not self._authorized():
            return
        path = urlparse(self.path).path
        for kind, store in [("bills", BILLS), ("payments", PAYMENTS)]:
            prefix = f"/v1/{kind}/"
            if path.startswith(prefix) and path.endswith("/void"):
                rec_id = path[len(prefix):-len("/void")]
                for rec in store.values():
                    if rec["id"] == rec_id:
                        rec["status"] = "void"
                        return self._send(200, {"data": {"id": rec_id, "status": "void"}})
                return self._send(404, {"error": {"code": "CONFLICT"}})
        self._send(404, {"error": {"code": "CONFLICT"}})


if __name__ == "__main__":
    HTTPServer(("127.0.0.1", 8787), BridgeHandler).serve_forever()
```

See [open-accounting-protocol.md](open-accounting-protocol.md) for the full specification including optional credit adjustments (`PUT /v1/credit-adjustments/{external_key}`), content-hashed attachments (`PUT /v1/bills/{id}/attachments/{sha256}` + `X-Attachment-Filename`), document links, and bank references.

---

## 5. Scheduled Catalog Sync & Drift Warnings

### Scheduled background catalog sync

By default, Payvy refreshes the ledger catalog only when someone clicks **Sync now** or runs `ledger.sync`. To keep accounts, periods, vendors, and segments fresh automatically for all active connections, set:

```env
PAYVY_LEDGER_SYNC_INTERVAL_SECS=21600   # 6 hours (min 300, max 604800 / 7 days; unset or 0 disables)
```

When enabled:
- `ledger_sync_worker` runs independently of `ledger_worker` and `ledger_oauth_worker` so catalog reads never block bill/payment posting or OAuth token renewal.
- Only `active` connections (excluding `needs_auth` / `needs_reauth` connections) whose `catalog_synced_at` is older than the interval are refreshed.
- Failing connections enter a cooldown (`min(interval, 15 minutes)` for transient errors, or full `interval` for `needs_auth`) instead of retrying every minute.
- Manual **Sync now** and `ledger.sync` remain available at any time.

#### Known limits

- **Pooled connection during catalog fetch:** `ledger.sync` reads the connection without row locks (`live_ledger_connection_read`), but the outbound catalog fetch runs inside the command's database transaction, so one pooled Postgres connection stays checked out for the duration of the sync (bounded by the 2-minute catalog timeout).
- **Per-process cooldowns across replicas:** `ledger_sync_worker` keeps its failure cooldown map in memory per server process. If you run multiple Payvy replicas with `PAYVY_LEDGER_SYNC_INTERVAL_SECS` enabled, each replica schedules syncs and tracks failure cooldowns independently (safe because `ledger.sync` is read-only/idempotent, though it can duplicate sync traffic).

### Mapping drift warnings

Whenever a synced account referenced by `ap_account_id`, `defaults.expense_account_id`, default coding segments (`department_id`, `class_id`, `location_id`), or `bank_account_map` — or a linked vendor — becomes inactive or archived in the remote books, `ledger.settings` returns structured entries in `drift_warnings` and **Settings → Ledger** displays a warning banner naming each affected mapping so an Admin can remap it before future posts fail.
