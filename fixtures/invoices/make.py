#!/usr/bin/env python3
"""Writes the sample documents in this directory: plain PDFs with known answers
in <name>.expected.json. Standard library only, so anyone can rebuild them:
python3 fixtures/invoices/make.py

The businesses are made up. To add a case, add a document below and its
expected answer; field names are those of payvy_domain::extraction::Draft,
plus line_count.
"""
import json
import pathlib

HERE = pathlib.Path(__file__).parent


def _page_stream(rows, encoding="latin-1"):
    def esc(s):
        return s.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")
    ops = []
    for x, y, size, bold, text in rows:
        ops.append(f"BT /{'F2' if bold else 'F1'} {size} Tf {x} {y} Td ({esc(text)}) Tj ET")
    return "\n".join(ops).encode(encoding)


def _assemble_pdf(objects):
    out = bytearray(b"%PDF-1.4\n")
    offsets = []
    for i, body in enumerate(objects, 1):
        offsets.append(len(out))
        out += b"%d 0 obj\n" % i + body + b"\nendobj\n"
    xref = len(out)
    out += b"xref\n0 %d\n0000000000 65535 f \n" % (len(objects) + 1)
    for o in offsets:
        out += b"%010d 00000 n \n" % o
    out += b"trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (len(objects) + 1, xref)
    return bytes(out)


def pdf(rows):
    """rows: (x, y, size, bold, text) in points from the bottom left."""
    stream = _page_stream(rows)
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
        b"/Resources << /Font << /F1 4 0 R /F2 5 0 R >> >> /Contents 6 0 R >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold >>",
        b"<< /Length %d >>\nstream\n" % len(stream) + stream + b"\nendstream",
    ]
    return _assemble_pdf(objects)


def multipage_pdf(pages_rows):
    """pages_rows: sequence of per-page row lists."""
    kids = []
    page_objects = []
    for idx, rows in enumerate(pages_rows):
        p_obj = 5 + idx * 2
        c_obj = p_obj + 1
        kids.append(f"{p_obj} 0 R".encode("ascii"))
        stream = _page_stream(rows)
        page_objects.append(
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
            b"/Resources << /Font << /F1 3 0 R /F2 4 0 R >> >> /Contents %d 0 R >>" % c_obj
        )
        page_objects.append(
            b"<< /Length %d >>\nstream\n" % len(stream) + stream + b"\nendstream"
        )
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [" + b" ".join(kids) + b"] /Count %d >>" % len(pages_rows),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold >>",
        *page_objects,
    ]
    return _assemble_pdf(objects)


def document_rows(head, meta, lines, totals, foot=()):
    """A typical layout: letterhead, a details block, a table, totals."""
    rows = []
    y = 740
    for i, text in enumerate(head):
        rows.append((50, y, 18 if i == 0 else 10, i == 0, text))
        y -= 22 if i == 0 else 14
    y = 640
    for label, value in meta:
        rows.append((360, y, 10, True, label))
        rows.append((470, y, 10, False, value))
        y -= 14
    y = min(y, 600) - 20
    rows.append((50, y, 10, True, "Description"))
    rows.append((470, y, 10, True, "Amount"))
    y -= 18
    for desc, amount in lines:
        rows.append((50, y, 10, False, desc))
        rows.append((470, y, 10, False, amount))
        y -= 14
    y -= 10
    for label, value in totals:
        rows.append((360, y, 10, True, label))
        rows.append((470, y, 10, label.upper().startswith(("TOTAL", "AMOUNT DUE", "BALANCE")), value))
        y -= 14
    y -= 20
    for text in foot:
        rows.append((50, y, 9, False, text))
        y -= 12
    return rows


def document(head, meta, lines, totals, foot=()):
    return pdf(document_rows(head, meta, lines, totals, foot))


def header_invoice(title, subtitle, bill_to, meta, lines, totals):
    """A word-processor layout with no letterhead or sender block: only a
    centered title and subtitle naming the vendor above the bill-to block."""
    rows = [
        (270, 740, 18, True, title),
        (140, 718, 11, False, subtitle),
    ]
    y = 674
    for i, text in enumerate(bill_to):
        rows.append((50, y, 10, i == 0, text))
        y -= 14
    my = 674
    for label, value in meta:
        rows.append((380, my, 10, True, label))
        rows.append((470, my, 10, False, value))
        my -= 14
    y = min(y, my) - 20
    rows.append((50, y, 10, True, "Description"))
    rows.append((470, y, 10, True, "Amount"))
    y -= 18
    for desc, amount in lines:
        rows.append((50, y, 10, False, desc))
        rows.append((470, y, 10, False, amount))
        y -= 16
    y -= 10
    for label, value in totals:
        rows.append((380, y, 10, True, label))
        rows.append((470, y, 10, True, value))
        y -= 14
    stream = _page_stream(rows, encoding="cp1252")
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
        b"/Resources << /Font << /F1 4 0 R /F2 5 0 R >> >> /Contents 6 0 R >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>",
        b"<< /Length %d >>\nstream\n" % len(stream) + stream + b"\nendstream",
    ]
    return _assemble_pdf(objects)


CASES = {
    "king-environmental-189727": (
        document(
            ["King Environmental, LLC", "12 Quarry Rd, Mesa, AZ 85201", "ar@kingenv.example"],
            [("INVOICE", ""), ("Invoice #", "189727"), ("Date", "11/01/2026"),
             ("Account", "004417"), ("Terms", "Net 30"), ("Due", "12/01/2026")],
            [("30 yd roll-off haul, 1420 Elm St", "300.00"), ("Disposal, 2.5 tons", "125.00")],
            [("Subtotal", "425.00"), ("Sales tax 8%", "34.00"), ("TOTAL DUE", "$459.00")],
            ["Please remit to King Environmental, PO Box 4410, Mesa AZ. Thank you for your business."],
        ),
        {"kind": "invoice", "vendor_name": "King Environmental", "invoice_number": "189727",
         "invoice_date": "2026-11-01", "due_date": "2026-12-01", "account_number": "004417",
         "tax_cents": 3400, "total_cents": 45900, "line_count": 2,
         "lines": [{"description":"30 yd roll-off haul, 1420 Elm St","amount_cents":30000}, {"description":"Disposal, 2.5 tons","amount_cents":12500}]},
    ),
    "desert-plumbing-5521": (
        document(
            ["Desert Plumbing & Drain", "880 W Broadway, Tempe, AZ", "(480) 555-0142"],
            [("INVOICE", ""), ("No.", "DP-5521"), ("Invoice date", "2026-10-28"),
             ("PO", "QR-2231"), ("Due date", "2026-11-12")],
            [("Service call", "95.00"), ("Replace 40 gal water heater", "1,280.00"),
             ("Haul away old unit", "45.00")],
            [("Total", "1,420.00")],
        ),
        {"kind": "invoice", "vendor_name": "Desert Plumbing & Drain", "invoice_number": "DP-5521",
         "invoice_date": "2026-10-28", "due_date": "2026-11-12", "po_number": "QR-2231",
         "tax_cents": None, "total_cents": 142000, "line_count": 3,
         "lines": [{"description":"Service call","amount_cents":9500}, {"description":"Replace 40 gal water heater","amount_cents":128000}, {"description":"Haul away old unit","amount_cents":4500}]},
    ),
    "mesa-electric-30117": (
        document(
            ["Mesa Electric Supply Co.", "3301 E Main St, Mesa, AZ"],
            [("INVOICE", ""), ("Invoice", "30117"), ("Date", "October 30, 2026"), ("Terms", "Due on receipt")],
            [("12/2 Romex, 250 ft (2)", "238.00"), ("20A breakers (10)", "112.50"),
             ("Contractor discount 10%", "-35.05")],
            [("Subtotal", "315.45"), ("Tax", "26.18"), ("Amount Due", "341.63")],
        ),
        {"kind": "invoice", "vendor_name": "Mesa Electric Supply", "invoice_number": "30117",
         "invoice_date": "2026-10-30", "tax_cents": 2618, "total_cents": 34163, "line_count": 3,
         "lines": [{"description":"12/2 Romex, 250 ft (2)","amount_cents":23800}, {"description":"20A breakers (10)","amount_cents":11250}, {"description":"Contractor discount 10%","amount_cents":-3505}]},
    ),
    "acme-supply-statement": (
        document(
            ["Acme Supply", "Statement of Account"],
            [("STATEMENT", ""), ("Statement date", "10/31/2026"), ("Account", "A-7781")],
            [("Inv 44120  09/30/2026", "512.00"), ("Inv 44388  10/14/2026", "87.25"),
             ("Payment received 10/20 - thank you", "-512.00")],
            [("Balance due", "87.25")],
            ["This is a statement, not an invoice. Please pay from your invoices."],
        ),
        {"kind": "statement", "vendor_name": "Acme Supply", "account_number": "A-7781"},
    ),
    "valley-fuel-credit-4410": (
        document(
            ["Valley Fuel Co."],
            [("CREDIT MEMO", ""), ("Credit #", "CM-4410"), ("Date", "11/03/2026"), ("Applies to", "Inv 9921")],
            [("Overbilled diesel, 40 gal @ 3.89", "-155.60")],
            [("Credit total", "(155.60)")],
        ),
        {"kind": "credit_memo", "vendor_name": "Valley Fuel", "invoice_number": "CM-4410",
         "total_cents": -15560},
    ),
    "acme-supply-190412": (
        document(
            ["Acme Supply", "400 Industrial Way, Mesa, AZ 85201", "ar@acmesupply.example"],
            [("INVOICE", ""), ("Invoice #", "190412"), ("Date", "12/01/2026"),
             ("Account", "A-7781"), ("Terms", "Net 30"), ("Due", "12/31/2026")],
            [("Monthly service, Dec 2026", "111.09")],
            [("Previous Balance", "$111.09"), ("Current Charges", "$111.09"), ("Total Due", "$222.18")],
            ["Please remit to Acme Supply, PO Box 7781, Mesa AZ."],
        ),
        {"kind": "invoice", "vendor_name": "Acme Supply", "invoice_number": "190412",
         "invoice_date": "2026-12-01", "due_date": "2026-12-31", "account_number": "A-7781",
         "previous_balance_cents": 11109, "payments_received_cents": None,
         "total_cents": 11109, "amount_due_cents": 22218, "line_count": 1,
         "lines": [{"description": "Monthly service, Dec 2026", "amount_cents": 11109}]},
    ),
    "acme-supply-191005": (
        document(
            ["Acme Supply", "400 Industrial Way, Mesa, AZ 85201", "ar@acmesupply.example"],
            [("INVOICE", ""), ("Invoice #", "191005"), ("Date", "01/01/2027"),
             ("Account", "A-7781"), ("Terms", "Net 30"), ("Due", "01/31/2027")],
            [("Monthly service, Jan 2027", "111.09")],
            [("Previous Balance", "$444.36"), ("Payment Received", "444.36-"),
             ("Current Charges", "$111.09"), ("Total Due", "$111.09")],
            ["Please remit to Acme Supply, PO Box 7781, Mesa AZ."],
        ),
        {"kind": "invoice", "vendor_name": "Acme Supply", "invoice_number": "191005",
         "invoice_date": "2027-01-01", "due_date": "2027-01-31", "account_number": "A-7781",
         "previous_balance_cents": 44436, "payments_received_cents": -44436,
         "total_cents": 11109, "amount_due_cents": 11109, "line_count": 1,
         "lines": [{"description": "Monthly service, Jan 2027", "amount_cents": 11109}]},
    ),
    "canyon-hardware-statement-credit": (
        multipage_pdf([
            document_rows(
                ["Canyon Hardware Supply", "210 Copper Ave, Flagstaff, AZ 86001", "ar@canyonhardware.example"],
                [("STATEMENT", ""), ("Statement date", "11/30/2026"), ("Account", "CH-4820"), ("Page", "1 of 2")],
                [("Inv CH-7710  11/02/2026", "410.00"),
                 ("Inv CH-7745  11/10/2026", "285.50"),
                 ("Inv CH-7790  11/16/2026", "190.00")],
                [],
                ["Statement continues on page 2. This is a statement, not an invoice."],
            ),
            document_rows(
                ["Canyon Hardware Supply", "Statement of Account (Continued)"],
                [("STATEMENT", ""), ("Statement date", "11/30/2026"), ("Account", "CH-4820"), ("Page", "2 of 2")],
                [("Inv CH-7812  11/20/2026", "145.00"),
                 ("Credit Memo CM-2041  11/24/2026 (Ref Inv CH-7745)", "(75.00)")],
                [("Balance due", "955.50")],
                ["This is a statement, not an invoice. Please pay from your invoices."],
            ),
            document_rows(
                ["Canyon Hardware Supply", "210 Copper Ave, Flagstaff, AZ 86001", "ar@canyonhardware.example"],
                [("CREDIT MEMO", ""), ("Credit #", "CM-2041"), ("Date", "11/24/2026"),
                 ("Account", "CH-4820"), ("Applies to invoice", "CH-7745")],
                [("Returned 3/4 in copper fittings (box of 25)", "-75.00")],
                [("Credit total", "($75.00)")],
                ["Credit applied to your account against invoice CH-7745."],
            ),
        ]),
        {"kind": "statement", "vendor_name": "Canyon Hardware Supply", "account_number": "CH-4820",
         "credit_drafts": [
             {"credit_number": "CM-2041", "credit_date": "2026-11-24", "amount_cents": 7500,
              "names_invoice_number": "CH-7745", "pages": [3]}
         ]},
    ),
    "redrock-glass-credit-1108": (
        document(
            ["Redrock Glass & Glazing", "540 N Granite St, Prescott, AZ 86301", "billing@redrockglass.example"],
            [("CREDIT MEMO", ""), ("Credit #", "CM-1108"), ("Date", "11/15/2026"),
             ("Applies to invoice", "RG-6042")],
            [("Pricing adjustment on tempered pane", "-35.00")],
            [("Credit total", "(35.00)")],
            ["Please deduct from your next remittance."],
        ),
        {"kind": "credit_memo", "vendor_name": "Redrock Glass & Glazing", "invoice_number": "CM-1108",
         "invoice_date": "2026-11-15", "total_cents": -3500, "line_count": 1,
         "lines": [{"description": "Pricing adjustment on tempered pane", "amount_cents": -3500}],
         "credit_drafts": [
             {"credit_number": "CM-1108", "credit_date": "2026-11-15", "amount_cents": 3500,
              "names_invoice_number": "RG-6042", "pages": [1]}
         ]},
    ),
    "northwind-dumpsters-1130": (
        header_invoice(
            "INVOICE",
            "NORTHWIND DUMPSTERS \u2022 Service dates: November 2\u201330, 2026",
            ["Invoice To", "[Customer / Company]"],
            [("Invoice #", "2026-1130"), ("Date", "12/01/2026"), ("Due", "12/15/2026")],
            [
                ("11/02/2026 - 20 yd dumpster haul, 410 Cedar Ave", "275.00"),
                ("11/05/2026 - 20 yd dumpster haul, 410 Cedar Ave", "275.00"),
                ("11/09/2026 - 30 yd dumpster swap, 820 Birch Rd", "350.00"),
                ("11/12/2026 - 20 yd dumpster haul, 410 Cedar Ave", "275.00"),
                ("11/16/2026 - 30 yd dumpster swap, 820 Birch Rd", "350.00"),
                ("11/19/2026 - 20 yd dumpster haul, 410 Cedar Ave", "275.00"),
                ("11/23/2026 - 30 yd dumpster swap, 820 Birch Rd", "350.00"),
                ("11/25/2026 - 20 yd dumpster haul, 410 Cedar Ave", "275.00"),
                ("11/27/2026 - Extra tonnage disposal, 1.5 tons", "112.50"),
                ("11/30/2026 - 30 yd dumpster pickup, 820 Birch Rd", "350.00"),
                ("Billing adjustment (late pickup credit)", "-25.00"),
            ],
            [("TOTAL DUE", "$2,862.50")],
        ),
        {
            "kind": "invoice",
            "vendor_name": "Northwind Dumpsters",
            "vendor_email": None,
            "account_number": None,
            "invoice_number": "2026-1130",
            "invoice_date": "2026-12-01",
            "due_date": "2026-12-15",
            "tax_cents": None,
            "total_cents": 286250,
            "line_count": 11,
            "lines": [
                {"description": "11/02/2026 - 20 yd dumpster haul, 410 Cedar Ave", "amount_cents": 27500},
                {"description": "11/05/2026 - 20 yd dumpster haul, 410 Cedar Ave", "amount_cents": 27500},
                {"description": "11/09/2026 - 30 yd dumpster swap, 820 Birch Rd", "amount_cents": 35000},
                {"description": "11/12/2026 - 20 yd dumpster haul, 410 Cedar Ave", "amount_cents": 27500},
                {"description": "11/16/2026 - 30 yd dumpster swap, 820 Birch Rd", "amount_cents": 35000},
                {"description": "11/19/2026 - 20 yd dumpster haul, 410 Cedar Ave", "amount_cents": 27500},
                {"description": "11/23/2026 - 30 yd dumpster swap, 820 Birch Rd", "amount_cents": 35000},
                {"description": "11/25/2026 - 20 yd dumpster haul, 410 Cedar Ave", "amount_cents": 27500},
                {"description": "11/27/2026 - Extra tonnage disposal, 1.5 tons", "amount_cents": 11250},
                {"description": "11/30/2026 - 30 yd dumpster pickup, 820 Birch Rd", "amount_cents": 35000},
                {"description": "Billing adjustment (late pickup credit)", "amount_cents": -2500},
            ],
        },
    ),
}

if __name__ == "__main__":
    for name, (body, expected) in CASES.items():
        (HERE / f"{name}.pdf").write_bytes(body)
        (HERE / f"{name}.expected.json").write_text(json.dumps(expected, indent=2) + "\n")
        print(name)
