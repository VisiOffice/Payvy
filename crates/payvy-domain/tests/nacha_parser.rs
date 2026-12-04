//! Independent-parser verification for `payvy_domain::nacha` using the
//! `bryl-nacha` crate (imported as `nacha`) plus byte-for-byte comparison
//! against a fixed known-good `.ach` fixture.

use chrono::{NaiveDate, NaiveTime};
use nacha::{File, ServiceClassCode, StandardEntryClass, TransactionCode};
use payvy_domain::nacha::{
    AccountType, DEFAULT_ENTRY_DESCRIPTION, Entry, FileRequest, LineEnding, OffsetAccount,
    Originator, SecCode, generate,
};

const KNOWN_GOOD_FIXTURE: &[u8] = include_bytes!("fixtures/nacha_known_good.ach");

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn t(h: u32, m: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(h, m, 0).unwrap()
}

fn known_good_request() -> FileRequest {
    FileRequest {
        originator: Originator {
            bank_name: "First Commercial Bank".into(),
            destination_routing: "021000021".into(),
            odfi_routing: "091000019".into(),
            immediate_origin: "1234567890".into(),
            company_id: "1987654321".into(),
            company_name: "Acme Corp".into(),
            entry_description: DEFAULT_ENTRY_DESCRIPTION.into(),
            line_ending: LineEnding::CrLf,
            balanced: false,
            offset: None,
            include_addenda: true,
        },
        entries: vec![
            Entry {
                beneficiary_name: "King Environmental".into(),
                routing_number: "121000248".into(),
                account_number: "000123456789".into(),
                account_type: AccountType::Checking,
                sec_code: SecCode::Ccd,
                amount_cents: 45_900,
                invoice_ref: "INV-2026-0041".into(),
            },
            Entry {
                beneficiary_name: "Desert Supply LLC".into(),
                routing_number: "071000013".into(),
                account_number: "88442211".into(),
                account_type: AccountType::Savings,
                sec_code: SecCode::Ccd,
                amount_cents: 125_050,
                invoice_ref: "INV-2026-0042".into(),
            },
            Entry {
                beneficiary_name: "Jane Smith".into(),
                routing_number: "011000015".into(),
                account_number: "5500112233".into(),
                account_type: AccountType::Checking,
                sec_code: SecCode::Ppd,
                amount_cents: 75_000,
                invoice_ref: "CONS-99".into(),
            },
        ],
        creation_date: d(2026, 12, 4),
        creation_time: t(9, 30),
        file_id_modifier: 'A',
        effective_date: d(2026, 12, 7),
        today: d(2026, 12, 4),
    }
}

fn parse_and_validate(contents: &[u8]) -> File {
    let parsed = File::read(contents).expect("independent bryl-nacha parser must accept file");
    let issues = parsed.validate();
    assert!(
        issues.is_empty(),
        "bryl-nacha reported validation issues: {issues:#?}"
    );
    parsed
}

#[test]
fn matches_known_good_fixture_byte_for_byte_and_passes_independent_parser() {
    let generated = generate(&known_good_request()).unwrap();
    assert_eq!(
        generated.contents.as_bytes(),
        KNOWN_GOOD_FIXTURE,
        "generated output drifted from fixed known-good fixture"
    );

    let parsed = parse_and_validate(KNOWN_GOOD_FIXTURE);
    assert_eq!(parsed.header.immediate_destination.to_string(), "021000021");
    assert_eq!(parsed.header.immediate_origin, "1234567890");
    assert_eq!(
        parsed.header.immediate_destination_name,
        "FIRST COMMERCIAL BANK"
    );
    assert_eq!(parsed.header.immediate_origin_name, "ACME CORP");
    assert_eq!(parsed.header.file_creation_date, d(2026, 12, 4));
    assert_eq!(parsed.header.file_creation_time, t(9, 30));
    assert_eq!(parsed.header.file_id_modifier.get(), 'A');

    assert_eq!(parsed.batches.len(), 2);

    let ccd = &parsed.batches[0];
    assert_eq!(ccd.header.service_class_code, ServiceClassCode::CreditsOnly);
    assert_eq!(ccd.header.standard_entry_class, StandardEntryClass::Ccd);
    assert_eq!(ccd.header.company_name, "ACME CORP");
    assert_eq!(ccd.header.company_id, "1987654321");
    assert_eq!(ccd.header.company_entry_description, "VENDOR PAY");
    assert_eq!(ccd.header.effective_entry_date, d(2026, 12, 7));
    assert_eq!(ccd.header.originating_dfi_id, 9_100_001);
    assert_eq!(ccd.header.batch_number, 1);
    assert_eq!(ccd.entries.len(), 2);
    assert_eq!(
        ccd.entries[0].detail.transaction_code,
        TransactionCode::CheckingCredit
    );
    assert_eq!(ccd.entries[0].detail.receiving_dfi.to_string(), "121000248");
    assert_eq!(
        ccd.entries[0].detail.receiving_dfi_account_number,
        "000123456789"
    );
    assert_eq!(ccd.entries[0].detail.amount, 45_900);
    assert_eq!(ccd.entries[0].detail.individual_id, "INV-2026-0041");
    assert_eq!(ccd.entries[0].detail.individual_name, "KING ENVIRONMENTAL");
    assert_eq!(ccd.entries[0].addenda.len(), 1);
    assert_eq!(
        ccd.entries[0].addenda[0].payment_related_information,
        "INV INV-2026-0041"
    );
    assert_eq!(
        ccd.entries[1].detail.transaction_code,
        TransactionCode::SavingsCredit
    );
    assert_eq!(ccd.entries[1].detail.amount, 125_050);
    assert_eq!(ccd.control.entry_addenda_count, 4);
    assert_eq!(ccd.control.entry_hash, 19_200_025);
    assert_eq!(ccd.control.total_debit_amount, 0);
    assert_eq!(ccd.control.total_credit_amount, 170_950);

    let ppd = &parsed.batches[1];
    assert_eq!(ppd.header.service_class_code, ServiceClassCode::CreditsOnly);
    assert_eq!(ppd.header.standard_entry_class, StandardEntryClass::Ppd);
    assert_eq!(ppd.header.batch_number, 2);
    assert_eq!(ppd.entries.len(), 1);
    assert_eq!(ppd.entries[0].detail.individual_name, "JANE SMITH");
    assert_eq!(ppd.entries[0].detail.amount, 75_000);
    assert_eq!(ppd.entries[0].addenda.len(), 1);
    assert_eq!(
        ppd.entries[0].addenda[0].payment_related_information,
        "INV CONS-99"
    );
    assert_eq!(ppd.control.entry_addenda_count, 2);
    assert_eq!(ppd.control.entry_hash, 1_100_001);

    assert_eq!(parsed.control.batch_count, 2);
    assert_eq!(parsed.control.block_count, 2);
    assert_eq!(parsed.control.entry_addenda_count, 6);
    assert_eq!(parsed.control.entry_hash, 20_300_026);
    assert_eq!(parsed.control.total_debit_amount, 0);
    assert_eq!(parsed.control.total_credit_amount, 245_950);
}

#[test]
fn balanced_mixed_file_with_lf_and_9_digit_immediate_origin_passes_independent_parser() {
    let mut req = known_good_request();
    req.originator.immediate_origin = "091000019".into();
    req.originator.company_id = "123456789".into();
    req.originator.line_ending = LineEnding::Lf;
    req.originator.balanced = true;
    req.originator.include_addenda = false;
    req.originator.offset = Some(OffsetAccount {
        routing_number: "091000019".into(),
        account_number: "9900112233".into(),
        account_type: AccountType::Checking,
    });
    // Include non-ASCII invoice refs to prove safe replacement produces valid ASCII.
    req.entries[0].invoice_ref = "INV—2026 / café #41".into();

    let generated = generate(&req).unwrap();
    assert!(!generated.contents.contains('\r'));
    assert_eq!(generated.total_debit_cents, 245_950);
    assert_eq!(generated.total_credit_cents, 245_950);

    let parsed = parse_and_validate(generated.contents.as_bytes());
    assert_eq!(parsed.header.immediate_origin, "091000019");
    assert_eq!(parsed.batches.len(), 2);

    for batch in &parsed.batches {
        assert_eq!(
            batch.header.service_class_code,
            ServiceClassCode::MixedDebitsAndCredits
        );
        assert_eq!(
            batch.control.total_debit_amount,
            batch.control.total_credit_amount
        );
        let offset = batch.entries.last().unwrap();
        assert_eq!(
            offset.detail.transaction_code,
            TransactionCode::CheckingDebit
        );
        assert_eq!(offset.detail.receiving_dfi_account_number, "9900112233");
        assert_eq!(offset.detail.amount, batch.control.total_credit_amount);
    }
    assert_eq!(
        parsed.batches[0].entries[0].detail.individual_id,
        "INV 2026 / CAF"
    );
    assert_eq!(parsed.control.total_debit_amount, 245_950);
    assert_eq!(parsed.control.total_credit_amount, 245_950);
}

#[test]
fn savings_offset_and_hash_wraparound_and_exact_block_pass_independent_parser() {
    // 1. Savings offset debit (`37`)
    let mut req = known_good_request();
    req.entries.truncate(1);
    req.originator.balanced = true;
    req.originator.include_addenda = false;
    req.originator.offset = Some(OffsetAccount {
        routing_number: "021000021".into(),
        account_number: "SAV-778899".into(),
        account_type: AccountType::Savings,
    });
    let out = generate(&req).unwrap();
    let parsed = parse_and_validate(out.contents.as_bytes());
    assert_eq!(
        parsed.batches[0].entries[1].detail.transaction_code,
        TransactionCode::SavingsDebit
    );

    // 2. Entry hash wraparound across 10 digits (200 entries × 80_000_000 = 16e9 -> 6e9)
    let mut wrap_req = known_good_request();
    wrap_req.originator.include_addenda = false;
    wrap_req.entries = (0..200)
        .map(|i| Entry {
            beneficiary_name: format!("Vendor {i:03}"),
            routing_number: "800000006".into(),
            account_number: format!("ACC{i:06}"),
            account_type: AccountType::Checking,
            sec_code: SecCode::Ccd,
            amount_cents: 500,
            invoice_ref: format!("INV-{i:04}"),
        })
        .collect();
    let wrapped = generate(&wrap_req).unwrap();
    let parsed_wrap = parse_and_validate(wrapped.contents.as_bytes());
    assert_eq!(parsed_wrap.control.entry_hash, 6_000_000_000);
    assert_eq!(parsed_wrap.control.entry_addenda_count, 200);
    assert_eq!(parsed_wrap.control.total_credit_amount, 100_000);

    // 3. Exact multiple of 10 records (6 entries -> 10 records -> 1 block, 0 filler lines)
    let mut exact_req = known_good_request();
    exact_req.originator.include_addenda = false;
    exact_req.entries = (0..6)
        .map(|i| Entry {
            beneficiary_name: format!("Exact Vendor {i}"),
            routing_number: "121000248".into(),
            account_number: "123456789".into(),
            account_type: AccountType::Checking,
            sec_code: SecCode::Ccd,
            amount_cents: 1_000,
            invoice_ref: format!("EX-{i}"),
        })
        .collect();
    let exact = generate(&exact_req).unwrap();
    let parsed_exact = parse_and_validate(exact.contents.as_bytes());
    assert_eq!(parsed_exact.control.block_count, 1);
    assert_eq!(exact.contents.lines().count(), 10);

    // 4. Interleaved PPD/CCD/PPD entries group cleanly into CCD batch 1 + PPD batch 2
    //    with strictly ascending trace numbers across the entire file.
    let mut interleaved = known_good_request();
    interleaved.originator.include_addenda = false;
    interleaved.entries = vec![
        Entry {
            beneficiary_name: "First Person".into(),
            routing_number: "011000015".into(),
            account_number: "abc-10001".into(),
            account_type: AccountType::Checking,
            sec_code: SecCode::Ppd,
            amount_cents: 1_000,
            invoice_ref: "P1".into(),
        },
        Entry {
            beneficiary_name: "Corp Vendor".into(),
            routing_number: "121000248".into(),
            account_number: "99887766".into(),
            account_type: AccountType::Checking,
            sec_code: SecCode::Ccd,
            amount_cents: 2_000,
            invoice_ref: "C1".into(),
        },
        Entry {
            beneficiary_name: "Second Person".into(),
            routing_number: "071000013".into(),
            account_number: "55443322".into(),
            account_type: AccountType::Savings,
            sec_code: SecCode::Ppd,
            amount_cents: 3_000,
            invoice_ref: "P2".into(),
        },
    ];
    let grouped = generate(&interleaved).unwrap();
    let parsed_grouped = parse_and_validate(grouped.contents.as_bytes());
    assert_eq!(parsed_grouped.batches.len(), 2);
    assert_eq!(
        parsed_grouped.batches[0].header.standard_entry_class,
        StandardEntryClass::Ccd
    );
    assert_eq!(parsed_grouped.batches[0].entries.len(), 1);
    assert_eq!(
        parsed_grouped.batches[0].entries[0]
            .detail
            .sequence_number(),
        1
    );
    assert_eq!(
        parsed_grouped.batches[1].header.standard_entry_class,
        StandardEntryClass::Ppd
    );
    assert_eq!(parsed_grouped.batches[1].entries.len(), 2);
    assert_eq!(
        parsed_grouped.batches[1].entries[0]
            .detail
            .receiving_dfi_account_number,
        "ABC-10001"
    );
    assert_eq!(
        parsed_grouped.batches[1].entries[0]
            .detail
            .sequence_number(),
        2
    );
    assert_eq!(
        parsed_grouped.batches[1].entries[1]
            .detail
            .sequence_number(),
        3
    );
}
