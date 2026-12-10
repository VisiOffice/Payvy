//! The words of the mail Payvy sends about signing in: the ordinary sign-in
//! link, the welcome a newly created company's first Admin gets instead, and
//! the invitation someone gets when an Admin adds them (it carries no link).
//!
//! Every message has a text part that is complete on its own, with the full
//! link, and an HTML part in one plain frame: inline styles only, one column,
//! no images, no fonts or anything else fetched from elsewhere, no tracking,
//! and the link exactly as issued. The frame sets no page background or body
//! text colour and declares `color-scheme: light dark`, so a mail client's
//! own light or dark colours apply; the few colours it does set (the brand
//! red of the wordmark's dot, the button, the note's bar and the step numbers,
//! and greys for fine print and the rule) read on both. A hidden first line
//! is what an inbox shows beside the subject.
//!
//! Everything a person supplied (company name, address, the operator's note)
//! goes through `escape` before it reaches the HTML part. This is open-source
//! and self-hosted by others, so nothing here names a price, a plan, a trial
//! or a site: the only address is the configured `PAYVY_PUBLIC_URL`, and
//! anything about terms arrives in the operator's `welcome_note`.

use crate::mailer::Mail;

/// What the welcome mail says, beyond the link.
pub struct Welcome<'a> {
    pub to: &'a str,
    /// The company's name as its people see it.
    pub company: &'a str,
    /// The sign-in link, opening in the new company.
    pub link: &'a str,
    /// `PAYVY_PUBLIC_URL`, without a trailing slash.
    pub public_url: &'a str,
    /// How long the link lasts.
    pub link_minutes: i64,
    /// Whether this server takes bills by email (`PAYVY_INBOUND_DOMAIN`): a
    /// new company has no address until a person creates one, so the step
    /// says where, and is left out where email intake is off.
    pub email_intake: bool,
    /// The operator's `welcome_note`, already validated: its own paragraph.
    pub note: Option<&'a str>,
}

/// `& < > " '` as entities, for text and for quoted attribute values.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

// Colours that read on a light or a dark client background: the brand red
// with white on it, a mid grey for fine print and a light grey rule.
const RED: &str = "#dc3e46";
const RED_EDGE: &str = "#b62b32";
const MUTED: &str = "#767676";
const RULE: &str = "#d4d4d0";
const FONT: &str =
    "-apple-system,BlinkMacSystemFont,'Segoe UI',Inter,Roboto,Helvetica,Arial,sans-serif";

/// The frame every HTML mail shares: the wordmark, the body and a closing
/// line. `title`, `preview` and `body` are already HTML; `preview` is the
/// line an inbox shows beside the subject, hidden in the message itself.
fn frame(title: &str, preview: &str, body: &str, public_url: &str) -> String {
    let url = escape(public_url);
    let host = escape(
        public_url
            .trim_start_matches("https://")
            .trim_start_matches("http://"),
    );
    format!(
        concat!(
            "<!doctype html>\n",
            "<html lang=\"en\">\n",
            "<head>\n",
            "<meta charset=\"utf-8\">\n",
            "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n",
            "<meta name=\"color-scheme\" content=\"light dark\">\n",
            "<meta name=\"supported-color-schemes\" content=\"light dark\">\n",
            "<title>{title}</title>\n",
            "</head>\n",
            "<body style=\"margin:0;padding:0;color-scheme:light dark;\">\n",
            "<div style=\"display:none;max-height:0;overflow:hidden;opacity:0;\">{preview}</div>\n",
            "<div style=\"max-width:520px;margin:0 auto;padding:32px 24px;",
            "font-family:{FONT};font-size:16px;line-height:1.55;\">\n",
            "<p style=\"margin:0 0 36px;font-size:26px;font-weight:760;letter-spacing:-1px;line-height:1;\">",
            "Payvy<span style=\"color:{RED};\">.</span></p>\n",
            "{body}",
            "<p style=\"margin:32px 0 0;font-size:13px;color:{MUTED};\">",
            "Payvy &middot; <a href=\"{url}\" style=\"color:{MUTED};\">{host}</a></p>\n",
            "</div>\n",
            "</body>\n",
            "</html>\n",
        ),
        title = title,
        preview = preview,
        body = body,
        url = url,
        host = host,
        FONT = FONT,
        RED = RED,
        MUTED = MUTED,
    )
}

/// The red button, and the fine print under it.
fn button(link: &str, label: &str, under: &str) -> String {
    format!(
        concat!(
            "<table role=\"presentation\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" style=\"margin:0 0 12px;\">",
            "<tr><td style=\"background-color:{RED};border-radius:6px;border-bottom:3px solid {RED_EDGE};\">",
            "<a href=\"{href}\" style=\"display:inline-block;padding:13px 24px;color:#ffffff;",
            "font-size:16px;font-weight:600;text-decoration:none;\">{label} &rarr;</a>",
            "</td></tr></table>\n",
            "<p style=\"margin:0 0 32px;font-size:14px;color:{MUTED};\">{under}</p>\n",
        ),
        href = escape(link),
        label = label,
        under = under,
        RED = RED,
        RED_EDGE = RED_EDGE,
        MUTED = MUTED,
    )
}

/// Fine print under a rule: why the mail came, and the link to copy if the
/// button doesn't work.
fn fine_print(why: &str, link: &str) -> String {
    let href = escape(link);
    format!(
        concat!(
            "<div style=\"margin:32px 0 0;padding:20px 0 0;border-top:1px solid {RULE};",
            "font-size:13px;line-height:1.6;color:{MUTED};\">\n",
            "<p style=\"margin:0 0 12px;\">{why}</p>\n",
            "<p style=\"margin:0;\">Button not working? Copy this link into your browser:<br>",
            "<a href=\"{href}\" style=\"color:{MUTED};word-break:break-all;\">{href}</a></p>\n",
            "</div>\n",
        ),
        why = why,
        href = href,
        RULE = RULE,
        MUTED = MUTED,
    )
}

/// The ordinary sign-in mail (`/auth/link`).
pub fn sign_in(to: &str, link: &str, link_minutes: i64) -> Mail {
    let rules = format!(
        "The link works once, for {link_minutes} minutes. If you didn't ask for it, ignore this email: nobody can sign in without opening it."
    );
    // Links are always `{PAYVY_PUBLIC_URL}/sign-in…` (auth::email_link).
    let public_url = link.split("/sign-in").next().unwrap_or(link);
    let body = format!(
        concat!(
            "<h1 style=\"margin:0 0 12px;font-size:24px;font-weight:650;letter-spacing:-0.5px;line-height:1.25;\">Sign in to Payvy</h1>\n",
            "<p style=\"margin:0 0 24px;\">Here's the link you asked for.</p>\n",
            "{button}",
            "{fine}",
        ),
        button = button(
            link,
            "Sign in to Payvy",
            &format!("Works once, for {link_minutes} minutes.")
        ),
        fine = fine_print(
            "If you didn't ask for it, ignore this email: nobody can sign in without opening it.",
            link
        ),
    );
    Mail {
        to: to.to_owned(),
        reply_to: None,
        from_name: None,
        subject: "Sign in to Payvy".into(),
        text: format!("Open this link to sign in to Payvy:\n\n{link}\n\n{rules}\n"),
        html: Some(frame(
            "Sign in to Payvy",
            "Your sign-in link for Payvy.",
            &body,
            public_url,
        )),
    }
}

/// What an invitation says (`person.add` with `send_invitation`, `person.invite`).
pub struct Invitation<'a> {
    pub to: &'a str,
    /// The invited person's name, as the Admin typed it.
    pub name: &'a str,
    pub company: &'a str,
    /// Who added them, by the name people know them by.
    pub invited_by: &'a str,
    /// Their roles, in words.
    pub roles: &'a [&'a str],
    /// `PAYVY_PUBLIC_URL`, without a trailing slash.
    pub public_url: &'a str,
}

/// Tells someone they were added to a company and how to sign in. It carries
/// no sign-in link, so it never expires and opening it proves nothing: they
/// enter their address on the sign-in page and get a link like anyone else.
pub fn invitation(i: &Invitation<'_>) -> Mail {
    let sign_in_page = format!("{}/sign-in", i.public_url);
    let roles = match i.roles {
        [] => String::new(),
        [one] => format!(" Your role is {one}."),
        many => format!(" Your roles are {}.", many.join(", ")),
    };
    let added = format!(
        "{} added you to {} on Payvy, where its bills are approved and paid.{roles}",
        i.invited_by, i.company
    );
    let how = format!(
        "Enter {} and Payvy emails you a sign-in link. There is no password.",
        i.to
    );
    let why = format!(
        "This was sent to {} because an Admin of {} added you. If you weren't expecting it, ignore this email: nothing happens unless you sign in.",
        i.to, i.company
    );
    let text = format!(
        "Hi {},\n\n{added}\n\nTo sign in, open:\n\n{sign_in_page}\n\n{how}\n\n{why}\n\nPayvy: {}\n",
        i.name, i.public_url
    );
    let company = escape(i.company);
    let mut body = format!(
        "<h1 style=\"margin:0 0 12px;font-size:26px;font-weight:650;letter-spacing:-0.6px;line-height:1.2;\">You've been added to {company}</h1>\n\
         <p style=\"margin:0 0 24px;\">Hi {}, {}</p>\n",
        escape(i.name),
        escape(&added)
    );
    body.push_str(&button(&sign_in_page, "Open Payvy", &escape(&how)));
    body.push_str(&fine_print(&escape(&why), &sign_in_page));
    // A name is one line of text; keep it one line in a header whatever it holds.
    let subject: String = format!("{} added you to {} on Payvy", i.invited_by, i.company)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let preview = format!("Sign in with {} to get started.", escape(i.to));
    Mail {
        to: i.to.to_owned(),
        reply_to: None,
        from_name: None,
        html: Some(frame(&escape(&subject), &preview, &body, i.public_url)),
        subject,
        text,
    }
}

/// One step of the welcome: a short title and what to do.
struct Step {
    title: &'static str,
    detail: String,
}

/// The first mail a newly created company's first Admin gets, in place of
/// the sign-in mail. Each step is something the product does for a company
/// that has just been created.
pub fn welcome(w: &Welcome<'_>) -> Mail {
    let sign_in_page = format!("{}/sign-in", w.public_url);
    let steps = [
        Step {
            title: "Send your first bill",
            detail: if w.email_intake {
                "Upload an invoice in the Inbox, or create your email-in address under Settings > Email-in address and forward bills to it.".into()
            } else {
                "Upload an invoice in the Inbox.".into()
            },
        },
        Step {
            title: "Connect the bank that pays",
            detail: "Under Settings > Bank. Payvy pays through Mercury from your own account, and never holds your money.".into(),
        },
        Step {
            title: "Add the people who approve",
            detail: format!(
                "Under Settings > People. Each of them signs in with their email at {sign_in_page}."
            ),
        },
    ];
    let why = format!(
        "{} was created in Payvy for {}. If you didn't ask for it, ignore this email: nobody can sign in without opening the link.",
        w.company, w.to
    );
    let expired = format!(
        "The link works once, for {} minutes. If it has expired, ask for a new one at {sign_in_page}.",
        w.link_minutes
    );

    // The text part: complete on its own, in the same order.
    let mut text = format!(
        "{} is ready in Payvy.\n\nSign in:\n\n{}\n\n{expired}\n\n",
        w.company, w.link
    );
    if let Some(note) = w.note {
        text.push_str(&format!("{note}\n\n"));
    }
    text.push_str("Three steps to your first payment:\n\n");
    for (i, step) in steps.iter().enumerate() {
        text.push_str(&format!("{}. {}. {}\n", i + 1, step.title, step.detail));
    }
    text.push_str(&format!("\n{why}\n\nPayvy: {}\n", w.public_url));

    let company = escape(w.company);
    let mut body = format!(
        "<h1 style=\"margin:0 0 12px;font-size:26px;font-weight:650;letter-spacing:-0.6px;line-height:1.2;\">{company} is ready</h1>\n\
         <p style=\"margin:0 0 24px;\">Welcome to Payvy. Sign in to send your first bill.</p>\n"
    );
    if let Some(note) = w.note {
        // Escaped text with its line breaks kept; never an anchor.
        body.push_str(&format!(
            "<p style=\"margin:0 0 28px;padding:2px 0 2px 14px;border-left:3px solid {RED};\">{}</p>\n",
            escape(note).replace('\n', "<br>")
        ));
    }
    body.push_str(&button(
        w.link,
        "Sign in to Payvy",
        &format!(
            "Works once, for {} minutes. Expired? <a href=\"{}\" style=\"color:{MUTED};\">Ask for a new link</a>.",
            w.link_minutes,
            escape(&sign_in_page)
        ),
    ));
    body.push_str(&format!(
        "<p style=\"margin:0 0 16px;font-size:12px;font-weight:600;letter-spacing:1.2px;text-transform:uppercase;color:{MUTED};\">Three steps to your first payment</p>\n\
         <table role=\"presentation\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" style=\"width:100%;\">\n"
    ));
    for (i, step) in steps.iter().enumerate() {
        body.push_str(&format!(
            concat!(
                "<tr>",
                "<td style=\"width:28px;padding:0 14px 20px 0;vertical-align:top;\">",
                "<div style=\"width:26px;height:26px;border:1.5px solid {RED};border-radius:50%;",
                "text-align:center;line-height:26px;font-size:13px;font-weight:700;color:{RED};\">{n}</div></td>",
                "<td style=\"padding:0 0 20px;vertical-align:top;\">",
                "<p style=\"margin:0 0 2px;font-weight:600;\">{title}</p>",
                "<p style=\"margin:0;font-size:15px;color:{MUTED};\">{detail}</p>",
                "</td></tr>\n",
            ),
            n = i + 1,
            title = step.title,
            detail = escape(&step.detail),
            RED = RED,
            MUTED = MUTED,
        ));
    }
    body.push_str("</table>\n");
    body.push_str(&fine_print(&escape(&why), w.link));

    let subject = format!("Welcome to Payvy: {} is ready", w.company);
    let preview = format!("Sign in to {company} and send your first bill.");
    Mail {
        to: w.to.to_owned(),
        reply_to: None,
        from_name: None,
        html: Some(frame(&escape(&subject), &preview, &body, w.public_url)),
        subject,
        text,
    }
}

/// What a vendor portal mail says: an invitation (`vendor.portal_invite`)
/// or a sign-in link asked for on the portal's front page. Both carry a
/// link that opens once; neither carries an amount, an id or anything about
/// the company's workflow.
pub struct PortalLink<'a> {
    pub to: &'a str,
    /// The contact's name, as a person at the company typed it.
    pub name: &'a str,
    pub company: &'a str,
    pub vendor: &'a str,
    /// `{PAYVY_PORTAL_URL}/portal/sign-in#token=...`.
    pub link: &'a str,
    /// The portal's front page, to ask for a new link.
    pub sign_in_page: &'a str,
    /// What the company set as the portal's sender name, else its name.
    pub from_name: &'a str,
    /// The company's reply-to (shared with remittance emails).
    pub reply_to: Option<&'a str>,
    /// "7 days", "30 minutes".
    pub lasts: &'a str,
}

/// Invites a vendor's contact to the company's vendor portal.
pub fn portal_invitation(p: &PortalLink<'_>) -> Mail {
    let subject = format!("{} invited you to its vendor portal", p.company);
    let rules = format!(
        "The link works once, for {}. After that, sign in at {} with this email address and a new link is sent to you.",
        p.lasts, p.sign_in_page
    );
    let why = format!(
        "Someone at {} added {} as a contact for {}. There is no account, password or fee. If you didn't expect this, ignore this email.",
        p.company, p.to, p.vendor
    );
    let text = format!(
        "Hello {},\n\n{} invited you to its vendor portal for {}.\n\nOpen this link to sign in:\n\n{}\n\n{rules}\n\n{why}\n",
        p.name, p.company, p.vendor, p.link
    );
    let body = format!(
        concat!(
            "<h1 style=\"margin:0 0 12px;font-size:24px;font-weight:650;letter-spacing:-0.5px;line-height:1.25;\">{company} invited you to its vendor portal</h1>\n",
            "<p style=\"margin:0 0 24px;\">Hello {name}, you can sign in for {vendor}.</p>\n",
            "{button}",
            "{fine}",
        ),
        company = escape(p.company),
        name = escape(p.name),
        vendor = escape(p.vendor),
        button = button(
            p.link,
            "Open the vendor portal",
            &format!("Works once, for {}.", escape(p.lasts))
        ),
        fine = fine_print(&escape(&format!("{why} {rules}")), p.link),
    );
    Mail {
        to: p.to.to_owned(),
        reply_to: p.reply_to.map(str::to_owned),
        from_name: Some(p.from_name.to_owned()),
        html: Some(plain_frame(
            &escape(&subject),
            &escape(&format!("Sign in for {}.", p.vendor)),
            &body,
        )),
        subject,
        text,
    }
}

/// Tells a vendor contact that the company left a message in the portal.
/// The message itself is not a field: this mail names the company and the
/// invoice and links to the sign-in page, never a one-time token and never
/// the words that were written.
pub struct PortalMessageNotice<'a> {
    pub to: &'a str,
    pub company: &'a str,
    pub vendor: &'a str,
    pub invoice_number: &'a str,
    pub sign_in_page: &'a str,
    pub from_name: &'a str,
    pub reply_to: Option<&'a str>,
}

pub fn portal_message_notice(p: &PortalMessageNotice<'_>) -> Mail {
    let subject = format!("{} sent you a message", p.company);
    let text = format!(
        "{company} sent you a message about invoice {invoice}, for {vendor}.\n\nThe message is in the vendor portal, not in this email. Sign in to read it and reply:\n\n{page}\n",
        company = p.company,
        invoice = p.invoice_number,
        vendor = p.vendor,
        page = p.sign_in_page,
    );
    let body = format!(
        concat!(
            "<h1 style=\"margin:0 0 12px;font-size:24px;font-weight:650;letter-spacing:-0.5px;line-height:1.25;\">{company} sent you a message</h1>\n",
            "<p style=\"margin:0 0 24px;\">It is about invoice {invoice}, for {vendor}. The message is in the vendor portal, not in this email.</p>\n",
            "{button}",
        ),
        company = escape(p.company),
        invoice = escape(p.invoice_number),
        vendor = escape(p.vendor),
        button = button(
            p.sign_in_page,
            "Sign in to read it",
            "The message is in the portal, not in this email."
        ),
    );
    Mail {
        to: p.to.to_owned(),
        reply_to: p.reply_to.map(str::to_owned),
        from_name: Some(p.from_name.to_owned()),
        html: Some(plain_frame(
            &escape(&subject),
            &escape(&format!(
                "A message from {} about invoice {}.",
                p.company, p.invoice_number
            )),
            &body,
        )),
        subject,
        text,
    }
}

/// The sign-in link a vendor contact asked for.
pub fn portal_sign_in(p: &PortalLink<'_>) -> Mail {
    let subject = format!("Sign in to {}'s vendor portal", p.company);
    let rules = format!(
        "The link works once, for {}. If you didn't ask for it, ignore this email: nobody can sign in without opening it.",
        p.lasts
    );
    let text = format!(
        "Open this link to sign in to {}'s vendor portal for {}:\n\n{}\n\n{rules}\n",
        p.company, p.vendor, p.link
    );
    let body = format!(
        concat!(
            "<h1 style=\"margin:0 0 12px;font-size:24px;font-weight:650;letter-spacing:-0.5px;line-height:1.25;\">Sign in to {company}'s vendor portal</h1>\n",
            "<p style=\"margin:0 0 24px;\">Here's the link you asked for, for {vendor}.</p>\n",
            "{button}",
            "{fine}",
        ),
        company = escape(p.company),
        vendor = escape(p.vendor),
        button = button(
            p.link,
            "Sign in",
            &format!("Works once, for {}.", escape(p.lasts))
        ),
        fine = fine_print(&escape(&rules), p.link),
    );
    Mail {
        to: p.to.to_owned(),
        reply_to: p.reply_to.map(str::to_owned),
        from_name: Some(p.from_name.to_owned()),
        html: Some(plain_frame(
            &escape(&subject),
            &escape(&format!("Your sign-in link for {}.", p.vendor)),
            &body,
        )),
        subject,
        text,
    }
}

/// Who hears that a vendor's payment details changed at a company.
pub struct DetailsChanged<'a> {
    pub to: &'a str,
    pub company: &'a str,
    pub vendor: &'a str,
    pub from_name: &'a str,
    pub reply_to: Option<&'a str>,
}

/// Tells a vendor's other contacts and its remittance address that the
/// company now pays it somewhere else (#184). No link, no account, no
/// amount: someone who took over a vendor's mailbox learns nothing from it,
/// and the real vendor knows to call.
pub fn payment_details_changed(d: &DetailsChanged<'_>) -> Mail {
    let subject = format!("Your payment details at {} were changed", d.company);
    let lines = [
        format!(
            "The bank details {} uses to pay {} were just changed.",
            d.company, d.vendor
        ),
        format!(
            "If you or someone at {} asked for this, there is nothing to do.",
            d.vendor
        ),
        format!(
            "If not, call {} at a number you already have for them, not one from an email, and ask them to stop paying the new account.",
            d.company
        ),
    ];
    let text = format!("{}\n\n{}\n\n{}\n", lines[0], lines[1], lines[2]);
    let body = format!(
        concat!(
            "<h1 style=\"margin:0 0 12px;font-size:24px;font-weight:650;letter-spacing:-0.5px;line-height:1.25;\">{subject}</h1>\n",
            "<p style=\"margin:0 0 16px;\">{a}</p>\n",
            "<p style=\"margin:0 0 16px;\">{b}</p>\n",
            "<p style=\"margin:0;\"><strong>{c}</strong></p>\n",
        ),
        subject = escape(&subject),
        a = escape(&lines[0]),
        b = escape(&lines[1]),
        c = escape(&lines[2]),
    );
    Mail {
        to: d.to.to_owned(),
        reply_to: d.reply_to.map(str::to_owned),
        from_name: Some(d.from_name.to_owned()),
        html: Some(plain_frame(
            &escape(&subject),
            &escape(&format!("If this wasn't {}, call {}.", d.vendor, d.company)),
            &body,
        )),
        subject,
        text,
    }
}

/// A payment's method in words, as a vendor reads it.
pub fn method_word(method: &str) -> &'static str {
    match method {
        "ach" => "ACH",
        "check" => "Check",
        "domestic_wire" | "wire" => "Wire",
        "real_time_payment" => "Real-time payment",
        "fednow" => "FedNow instant payment",
        "card" => "Card",
        "cash" => "Cash",
        _ => "Another way",
    }
}

fn timing_line(method: &str) -> &'static str {
    match method {
        "ach" => "ACH payments usually take a few business days to arrive.",
        "domestic_wire" | "wire" => "Wire payments usually arrive the same or next business day.",
        "check" => "A check payment is sent by mail and can take several days to arrive.",
        "real_time_payment" => "Real-time payments usually arrive within minutes.",
        "fednow" => "FedNow payments usually arrive within minutes.",
        _ => "Payments can take a few business days to arrive.",
    }
}

fn money(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, (cents % 100).abs())
}

fn day(d: chrono::NaiveDate) -> String {
    format!("{}", d.format("%B %d, %Y"))
}

/// What a remittance email says, per kind. Everything a person typed is
/// escaped in the HTML part; there are no links anywhere in this mail.
pub struct Remittance<'a> {
    pub to: &'a str,
    pub reply_to: Option<&'a str>,
    /// bank, card, or outside.
    pub kind: &'a str,
    pub company: &'a str,
    pub vendor: &'a str,
    pub amount_cents: i64,
    pub method: &'a str,
    /// The date it was sent, charged, or recorded paid.
    pub on: chrono::NaiveDate,
    pub invoice: Invoice,
    pub other_invoices: Vec<Invoice>,
    pub bill_memo: Option<&'a str>,
    /// What the vendor sees on the bank transaction (bank kind only).
    pub bank_memo: Option<&'a str>,
    /// The card the vendor charged, last four (card kind only).
    pub card_last_four: Option<&'a str>,
    /// What a person typed as the payment reference (outside kind only).
    pub reference: Option<&'a str>,
    /// The vendor portal's sign-in address, written out and not linked.
    /// None leaves the mail as it was: no address and no link.
    pub portal_address: Option<&'a str>,
}

pub struct Invoice {
    pub number: String,
    pub date: chrono::NaiveDate,
    pub paid_cents: i64,
    pub invoiced_cents: i64,
    pub credits: Vec<(String, i64)>,
    /// Cents withheld, and the note a person wrote for the vendor. The
    /// note is omitted when they left it blank. The dispute's internal
    /// reason is not a field and is never printed.
    pub dispute: Option<(i64, Option<String>)>,
}

/// The frame for mail that carries no link at all: the wordmark, the
/// body, and no anchor anywhere.
fn plain_frame(title: &str, preview: &str, body: &str) -> String {
    format!(
        concat!(
            "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n",
            "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n",
            "<meta name=\"color-scheme\" content=\"light dark\">\n",
            "<meta name=\"supported-color-schemes\" content=\"light dark\">\n<title>{title}</title>\n</head>\n",
            "<body style=\"margin:0;padding:0;color-scheme:light dark;\">\n",
            "<div style=\"display:none;max-height:0;overflow:hidden;opacity:0;\">{preview}</div>\n",
            "<div style=\"max-width:520px;margin:0 auto;padding:32px 24px;font-family:{FONT};font-size:16px;line-height:1.55;\">\n",
            "<p style=\"margin:0 0 36px;font-size:26px;font-weight:760;letter-spacing:-1px;line-height:1;\">",
            "Payvy<span style=\"color:{RED};\">.</span></p>\n{body}</div>\n</body>\n</html>\n",
        ),
        title = title,
        preview = preview,
        body = body,
        FONT = FONT,
        RED = RED,
    )
}

fn row(label: &str, value: &str) -> String {
    format!(
        "<p style=\"margin:0 0 8px;\"><span style=\"color:{MUTED};\">{label}:</span> {value}</p>\n",
        label = label,
        value = value,
        MUTED = MUTED,
    )
}

/// A remittance advice: what was paid, how, when, and for which invoice.
/// No account digits, no links, no ids, nothing about approvals.
pub fn remittance(r: &Remittance<'_>) -> Mail {
    let grouped = !r.other_invoices.is_empty();
    let subject = match r.kind {
        "outside" => format!(
            "Invoice {} recorded as paid by {}",
            r.invoice.number, r.company
        ),
        _ if grouped => format!(
            "Payment from {}: {} invoices",
            r.company,
            1 + r.other_invoices.len()
        ),
        _ => format!("Payment from {}: invoice {}", r.company, r.invoice.number),
    };
    let method = method_word(r.method);
    let mut lines: Vec<String> = Vec::new();
    let intro = match r.kind {
        "card" => format!(
            "{} charged the card on file for {}.",
            r.vendor,
            if grouped {
                "these invoices"
            } else {
                "this invoice"
            }
        ),
        "outside" => format!("{} recorded this invoice as paid.", r.company),
        _ => format!("{} sent a payment to {}.", r.company, r.vendor),
    };
    lines.push(format!("Amount: {}", money(r.amount_cents)));
    match r.kind {
        "card" => {
            if let Some(last_four) = r.card_last_four.filter(|s| !s.is_empty()) {
                lines.push(format!("Paid by: the card charged, ending {last_four}"));
            }
            lines.push(format!("Charged: {}", day(r.on)));
        }
        "outside" => {
            lines.push(format!("Method: {method}"));
            lines.push(format!("Recorded paid: {}", day(r.on)));
            if let Some(reference) = r.reference {
                lines.push(format!("Reference: {reference}"));
            }
        }
        _ => {
            lines.push(format!("Method: {method}"));
            lines.push(format!("Date sent: {}", day(r.on)));
        }
    }
    for inv in std::iter::once(&r.invoice).chain(&r.other_invoices) {
        let mut heading = format!("Invoice: {} dated {}", inv.number, day(inv.date));
        let adjusted = !inv.credits.is_empty() || inv.dispute.is_some();
        if grouped && !adjusted {
            heading.push_str(&format!(": {}", money(inv.paid_cents)));
        }
        lines.push(heading);
        if adjusted {
            lines.push(format!("Invoiced: {}", money(inv.invoiced_cents)));
            for (number, cents) in &inv.credits {
                lines.push(format!("Credit: {number}, {}", money(*cents)));
            }
            if let Some((withheld, note)) = &inv.dispute {
                lines.push(format!("Withheld as disputed: {}", money(*withheld)));
                if let Some(note) = note {
                    lines.push(format!("Note: {note}"));
                }
            }
            lines.push(format!("Amount paid: {}", money(inv.paid_cents)));
        }
    }
    if let Some(memo) = r.bill_memo {
        lines.push(format!("Invoice memo: {memo}"));
    }
    if r.kind == "bank" {
        if let Some(memo) = r.bank_memo {
            lines.push(format!("On the bank transaction, the memo reads: {memo}"));
        }
        lines.push(timing_line(r.method).to_owned());
    }
    if r.kind == "outside" {
        lines.push(format!(
            "This is {}'s record of a payment made another way.",
            r.company
        ));
    }
    // Written out, so the line splits into a label and a value like the
    // others. The HTML builder escapes both and adds no anchor.
    if let Some(address) = r.portal_address.filter(|address| !address.is_empty()) {
        lines.push(format!("Your vendor portal: {address}"));
    }
    let text = format!("{intro}\n\n{}\n", lines.join("\n"));

    let mut body = format!(
        "<h1 style=\"margin:0 0 12px;font-size:24px;font-weight:650;letter-spacing:-0.5px;line-height:1.25;\">{}</h1>\n",
        escape(&intro)
    );
    for line in &lines {
        let (label, value) = line.split_once(": ").unwrap_or((line.as_str(), ""));
        body.push_str(&row(&escape(label), &escape(value)));
    }
    Mail {
        to: r.to.to_owned(),
        reply_to: r.reply_to.map(str::to_owned),
        from_name: None,
        subject: subject.clone(),
        text,
        html: Some(plain_frame(
            &escape(&subject),
            &escape(&format!(
                "{} · {} · invoice {}",
                money(r.amount_cents),
                method,
                r.invoice.number
            )),
            &body,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "https://app.payvy.example/sign-in#token=0000000000000000000000000000000000000000000000000000000000000000";

    fn sample<'a>(company: &'a str, note: Option<&'a str>) -> Welcome<'a> {
        Welcome {
            to: "robert@example.com",
            company,
            link: LINK,
            public_url: "https://app.payvy.example",
            link_minutes: 15,
            email_intake: true,
            note,
        }
    }

    #[test]
    fn the_sign_in_text_is_what_it_always_was() {
        let mail = sign_in("robert@example.com", LINK, 15);
        assert_eq!(mail.subject, "Sign in to Payvy");
        assert_eq!(
            mail.text,
            format!(
                "Open this link to sign in to Payvy:\n\n{LINK}\n\nThe link works once, for 15 minutes. If you didn't ask for it, ignore this email: nobody can sign in without opening it.\n"
            )
        );
        let html = mail.html.unwrap();
        // The link is the button's target and is shown again to copy.
        assert_eq!(html.matches(&format!("href=\"{LINK}\"")).count(), 2);
        assert!(html.contains(&format!(">{LINK}</a>")));
        assert!(html.contains("nobody can sign in without opening it."));
        assert!(!html.contains("Three steps"));
    }

    #[test]
    fn the_invitation_says_who_added_them_and_carries_no_sign_in_link() {
        let mail = invitation(&Invitation {
            to: "dana@example.com",
            name: "Dana <b>Lee</b>",
            company: "Quarry & Sons",
            invited_by: "Robert O'Neill",
            roles: &["Approver", "Payment releaser"],
            public_url: "https://app.payvy.example",
        });
        assert_eq!(
            mail.subject,
            "Robert O'Neill added you to Quarry & Sons on Payvy"
        );
        assert_eq!(
            mail.text,
            "Hi Dana <b>Lee</b>,\n\nRobert O'Neill added you to Quarry & Sons on Payvy, where its bills are approved and paid. Your roles are Approver, Payment releaser.\n\nTo sign in, open:\n\nhttps://app.payvy.example/sign-in\n\nEnter dana@example.com and Payvy emails you a sign-in link. There is no password.\n\nThis was sent to dana@example.com because an Admin of Quarry & Sons added you. If you weren't expecting it, ignore this email: nothing happens unless you sign in.\n\nPayvy: https://app.payvy.example\n"
        );
        let html = mail.html.unwrap();
        // Nothing in it signs anyone in.
        assert!(!mail.text.contains("token") && !html.contains("token"));
        assert_eq!(
            html.matches("href=\"https://app.payvy.example/sign-in\"")
                .count(),
            2
        );
        // What people typed is escaped.
        assert!(html.contains("Hi Dana &lt;b&gt;Lee&lt;/b&gt;,"));
        assert!(html.contains(">You've been added to Quarry &amp; Sons</h1>"));
        assert!(!html.contains("<b>Lee</b>"));
    }

    #[test]
    fn an_invitation_with_one_role_names_it() {
        let mail = invitation(&Invitation {
            to: "dana@example.com",
            name: "Dana",
            company: "Quarry Rentals",
            invited_by: "robert\nBcc: x@example.com",
            roles: &["AP clerk"],
            public_url: "https://app.payvy.example",
        });
        assert!(mail.text.contains(" Your role is AP clerk.\n"));
        assert!(!mail.subject.contains('\n'));
    }

    #[test]
    fn the_welcome_names_the_company_and_carries_the_link_in_both_parts() {
        let mail = welcome(&sample("Quarry Rentals", None));
        assert_eq!(mail.subject, "Welcome to Payvy: Quarry Rentals is ready");
        assert!(
            mail.text
                .starts_with("Quarry Rentals is ready in Payvy.\n\nSign in:\n\n")
        );
        assert!(mail.text.contains(LINK));
        assert!(mail.text.contains(
            "If it has expired, ask for a new one at https://app.payvy.example/sign-in."
        ));
        assert!(mail.text.contains(
            "Quarry Rentals was created in Payvy for robert@example.com. If you didn't ask for it, ignore this email: nobody can sign in without opening the link."
        ));
        assert!(mail.text.ends_with("\nPayvy: https://app.payvy.example\n"));
        let html = mail.html.unwrap();
        assert_eq!(html.matches(&format!("href=\"{LINK}\"")).count(), 2);
        assert!(html.contains(">Quarry Rentals is ready</h1>"));
        assert!(html.contains("Quarry Rentals was created in Payvy for robert@example.com."));
        // The inbox preview line, hidden in the message itself.
        assert!(html.contains(
            "display:none;max-height:0;overflow:hidden;opacity:0;\">Sign in to Quarry Rentals and send your first bill.</div>"
        ));
    }

    #[test]
    fn html_mail_fetches_nothing_and_styles_inline() {
        for mail in [
            sign_in("robert@example.com", LINK, 15),
            welcome(&sample("Quarry Rentals", Some("A note."))),
        ] {
            let html = mail.html.unwrap();
            for banned in [
                "<img",
                "<style",
                "<link",
                "<script",
                "@import",
                "@font-face",
                "url(",
                "src=",
                "background=",
            ] {
                assert!(!html.contains(banned), "{banned} in {html}");
            }
            assert!(html.contains("<meta name=\"color-scheme\" content=\"light dark\">"));
            // Every link goes to the configured app and nowhere else.
            for (at, _) in html.match_indices("href=\"") {
                assert!(
                    html[at + 6..].starts_with("https://app.payvy.example"),
                    "{}",
                    &html[at..at + 60]
                );
            }
        }
    }

    #[test]
    fn what_people_typed_is_escaped_in_the_html_part_only() {
        let company = "<script>alert(1)</script> & Sons \"Ltd\"";
        let note = "<a href=\"https://evil.example\">Free</a> & <b>bold</b>";
        let mail = welcome(&sample(company, Some(note)));
        // The text part and the subject say exactly what was typed.
        assert!(mail.subject.contains(company));
        assert!(mail.text.contains(company));
        assert!(mail.text.contains(note));
        let html = mail.html.unwrap();
        assert!(!html.contains("<script"));
        assert!(!html.contains("<b>"));
        assert!(!html.contains("evil.example\">"));
        assert!(html.contains(
            "&lt;script&gt;alert(1)&lt;/script&gt; &amp; Sons &quot;Ltd&quot; is ready</h1>"
        ));
        assert!(html.contains(
            "&lt;script&gt;alert(1)&lt;/script&gt; &amp; Sons &quot;Ltd&quot; was created"
        ));
        assert!(html.contains("<title>Welcome to Payvy: &lt;script&gt;"));
        assert!(html.contains(
            "&lt;a href=&quot;https://evil.example&quot;&gt;Free&lt;/a&gt; &amp; &lt;b&gt;bold&lt;/b&gt;"
        ));
        // The note made no link: the only anchors are the mail's own (the
        // button, a new link, the link to copy and the closing line).
        assert_eq!(html.matches("<a ").count(), 4);
    }

    #[test]
    fn the_note_is_its_own_paragraph_or_absent() {
        let with = welcome(&sample("Quarry Rentals", Some("Line one.\nLine two.")));
        assert!(
            with.text
                .contains("\n\nLine one.\nLine two.\n\nThree steps to your first payment:\n")
        );
        assert!(
            with.html
                .as_deref()
                .unwrap()
                .contains("border-left:3px solid #dc3e46;\">Line one.<br>Line two.</p>\n")
        );

        let without = welcome(&sample("Quarry Rentals", None));
        assert!(
            without
                .text
                .contains("/sign-in.\n\nThree steps to your first payment:\n")
        );
        let html = without.html.unwrap();
        assert!(!html.contains("border-left:3px"));
        assert_eq!(
            html.matches("<p ").count() + 1,
            with.html.unwrap().matches("<p ").count()
        );
    }

    #[test]
    fn the_email_in_step_is_only_offered_where_email_intake_is_on() {
        let mut w = sample("Quarry Rentals", None);
        assert!(welcome(&w).text.contains("Settings > Email-in address"));
        w.email_intake = false;
        let mail = welcome(&w);
        assert!(!mail.text.contains("Email-in"));
        assert!(
            mail.text
                .contains("1. Send your first bill. Upload an invoice in the Inbox.\n")
        );
        assert!(!mail.html.unwrap().contains("Email-in"));
    }

    #[test]
    fn the_core_states_no_price_plan_or_site_of_its_own() {
        let mail = welcome(&sample("Quarry Rentals", None));
        for part in [mail.text.to_lowercase(), mail.html.unwrap().to_lowercase()] {
            for word in [
                "trial",
                "plan",
                "price",
                "$",
                "payvy.com",
                "billing",
                "unsubscribe",
            ] {
                assert!(!part.contains(word), "{word}");
            }
        }
    }

    /// Writes both mails where `PAYVY_MAIL_PREVIEW_DIR` points, to open in a
    /// browser: `PAYVY_MAIL_PREVIEW_DIR=/tmp/mail cargo test -p payvy-server --lib emails`.
    #[test]
    fn preview_files() {
        let Ok(dir) = std::env::var("PAYVY_MAIL_PREVIEW_DIR") else {
            return;
        };
        let dir = std::path::Path::new(&dir);
        let note = "Your 14-day trial has started, no card needed. Add a plan in Settings > Billing before it ends.";
        for (name, mail) in [
            ("welcome", welcome(&sample("Quarry Rentals", Some(note)))),
            ("sign-in", sign_in("robert@example.com", LINK, 15)),
            (
                "invitation",
                invitation(&Invitation {
                    to: "dana@example.com",
                    name: "Dana Lee",
                    company: "Quarry Rentals",
                    invited_by: "Robert O'Neill",
                    roles: &["Approver", "Payment releaser"],
                    public_url: "https://app.payvy.example",
                }),
            ),
            (
                "remittance",
                remittance(&Remittance {
                    to: "ar@acme.example",
                    reply_to: Some("ap@quarry.example"),
                    kind: "bank",
                    company: "Quarry Rentals",
                    vendor: "Acme Supply",
                    amount_cents: 142_000,
                    method: "ach",
                    on: chrono::NaiveDate::from_ymd_opt(2027, 1, 16).unwrap(),
                    invoice: Invoice {
                        number: "INV-1042".into(),
                        date: chrono::NaiveDate::from_ymd_opt(2027, 1, 10).unwrap(),
                        paid_cents: 142_000,
                        invoiced_cents: 142_000,
                        credits: Vec::new(),
                        dispute: None,
                    },
                    other_invoices: Vec::new(),
                    bill_memo: Some("Monthly hauling"),
                    bank_memo: Some("Invoice INV-1042"),
                    card_last_four: None,
                    reference: None,
                    portal_address: None,
                }),
            ),
        ] {
            std::fs::write(dir.join(format!("{name}.html")), mail.html.unwrap()).unwrap();
            std::fs::write(dir.join(format!("{name}.txt")), mail.text).unwrap();
        }
    }
}

#[cfg(test)]
mod remittance_tests {
    use super::*;

    fn bank_remittance() -> Mail {
        remittance(&Remittance {
            to: "ar@acme.example",
            reply_to: Some("ap@quarry.example"),
            kind: "bank",
            company: "Quarry Rentals",
            vendor: "Acme Supply",
            amount_cents: 142_000,
            method: "ach",
            on: chrono::NaiveDate::from_ymd_opt(2027, 1, 16).unwrap(),
            invoice: Invoice {
                number: "INV-1042".into(),
                date: chrono::NaiveDate::from_ymd_opt(2027, 1, 10).unwrap(),
                paid_cents: 142_000,
                invoiced_cents: 142_000,
                credits: Vec::new(),
                dispute: None,
            },
            other_invoices: Vec::new(),
            bill_memo: Some("Monthly hauling"),
            bank_memo: Some("Invoice INV-1042"),
            card_last_four: None,
            reference: None,
            portal_address: None,
        })
    }

    #[test]
    fn a_bank_remittance_says_what_was_sent_and_nothing_forbidden() {
        let mail = bank_remittance();
        assert_eq!(
            mail.subject,
            "Payment from Quarry Rentals: invoice INV-1042"
        );
        assert_eq!(mail.reply_to.as_deref(), Some("ap@quarry.example"));
        for part in [&mail.text, mail.html.as_ref().unwrap()] {
            assert!(part.contains("Quarry Rentals"), "{part}");
            assert!(part.contains("Acme Supply"), "{part}");
            assert!(part.contains("$1420.00"), "{part}");
            assert!(part.contains("ACH"), "{part}");
            assert!(part.contains("January 16, 2027"), "{part}");
            assert!(part.contains("INV-1042"), "{part}");
            assert!(part.contains("Invoice INV-1042"), "{part}");
            // No links, no account digits, no internal ids.
            assert!(!part.contains("href="), "{part}");
            assert!(!part.contains("http"), "{part}");
            assert!(!part.contains("4410"), "{part}");
        }
    }

    #[test]
    fn card_and_outside_wording_reads_as_what_happened() {
        let card = remittance(&Remittance {
            to: "ar@acme.example",
            reply_to: None,
            kind: "card",
            company: "Quarry Rentals",
            vendor: "Acme Supply",
            amount_cents: 5000,
            method: "card",
            on: chrono::NaiveDate::from_ymd_opt(2027, 1, 16).unwrap(),
            invoice: Invoice {
                number: "INV-9".into(),
                date: chrono::NaiveDate::from_ymd_opt(2027, 1, 10).unwrap(),
                paid_cents: 5000,
                invoiced_cents: 5000,
                credits: Vec::new(),
                dispute: None,
            },
            other_invoices: Vec::new(),
            bill_memo: None,
            bank_memo: None,
            card_last_four: Some("4242"),
            reference: None,
            portal_address: None,
        });
        assert!(card.text.contains("charged the card on file"));
        assert!(card.text.contains("ending 4242"));

        let outside = remittance(&Remittance {
            to: "ar@acme.example",
            reply_to: None,
            kind: "outside",
            company: "Quarry Rentals",
            vendor: "Acme Supply",
            amount_cents: 5000,
            method: "check",
            on: chrono::NaiveDate::from_ymd_opt(2027, 1, 16).unwrap(),
            invoice: Invoice {
                number: "INV-9".into(),
                date: chrono::NaiveDate::from_ymd_opt(2027, 1, 10).unwrap(),
                paid_cents: 5000,
                invoiced_cents: 5000,
                credits: Vec::new(),
                dispute: None,
            },
            other_invoices: Vec::new(),
            bill_memo: None,
            bank_memo: None,
            card_last_four: None,
            reference: Some("CHK-77"),
            portal_address: None,
        });
        assert!(outside.subject.contains("recorded as paid"));
        assert!(outside.text.contains("recorded this invoice as paid"));
        assert!(outside.text.contains("CHK-77"));
        assert!(!outside.text.contains("sent a payment"));
    }

    #[test]
    fn typed_text_is_escaped_in_remittance_html_only() {
        let escaped = remittance(&Remittance {
            to: "ar@acme.example",
            reply_to: None,
            kind: "bank",
            company: "<b>Quarry</b>",
            vendor: "Acme <script>x</script>",
            amount_cents: 100,
            method: "ach",
            on: chrono::NaiveDate::from_ymd_opt(2027, 1, 16).unwrap(),
            invoice: Invoice {
                number: "INV-1".into(),
                date: chrono::NaiveDate::from_ymd_opt(2027, 1, 10).unwrap(),
                paid_cents: 100,
                invoiced_cents: 100,
                credits: Vec::new(),
                dispute: None,
            },
            other_invoices: Vec::new(),
            bill_memo: Some("<i>note</i>"),
            bank_memo: Some("Invoice INV-1"),
            card_last_four: None,
            reference: None,
            portal_address: None,
        });
        let html = escaped.html.unwrap();
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(escaped.text.contains("<script>x</script>"));
    }

    #[test]
    fn the_portal_address_is_written_out_and_not_linked() {
        let off = bank_remittance();
        assert!(!off.text.contains("http"));
        assert!(!off.text.contains("vendor portal"));

        let on = remittance(&Remittance {
            to: "ar@acme.example",
            reply_to: Some("ap@quarry.example"),
            kind: "bank",
            company: "Quarry Rentals",
            vendor: "Acme Supply",
            amount_cents: 142_000,
            method: "ach",
            on: chrono::NaiveDate::from_ymd_opt(2027, 1, 16).unwrap(),
            invoice: Invoice {
                number: "INV-1042".into(),
                date: chrono::NaiveDate::from_ymd_opt(2027, 1, 10).unwrap(),
                paid_cents: 142_000,
                invoiced_cents: 142_000,
                credits: Vec::new(),
                dispute: None,
            },
            other_invoices: Vec::new(),
            bill_memo: Some("Monthly hauling"),
            bank_memo: Some("Invoice INV-1042"),
            card_last_four: None,
            reference: None,
            portal_address: Some("https://vendors.example.com/portal/sign-in"),
        });
        let address = "https://vendors.example.com/portal/sign-in";
        assert!(on.text.contains(&format!("Your vendor portal: {address}")));
        let html = on.html.unwrap();
        assert!(html.contains(address));
        assert!(!html.contains("href="));
        assert!(!html.contains("<a"));
    }

    #[test]
    fn a_short_payment_shows_the_vendor_note_and_not_an_internal_reason() {
        let mail = remittance(&Remittance {
            to: "ar@acme.example",
            reply_to: None,
            kind: "bank",
            company: "Quarry",
            vendor: "Acme",
            amount_cents: 8500,
            method: "ach",
            on: chrono::NaiveDate::from_ymd_opt(2027, 1, 20).unwrap(),
            invoice: Invoice {
                number: "INV-9".into(),
                date: chrono::NaiveDate::from_ymd_opt(2027, 1, 2).unwrap(),
                paid_cents: 8500,
                invoiced_cents: 10000,
                credits: Vec::new(),
                dispute: Some((1500, Some("<script>alert(1)</script>".into()))),
            },
            other_invoices: Vec::new(),
            bill_memo: None,
            bank_memo: None,
            card_last_four: None,
            reference: None,
            portal_address: None,
        });
        assert!(
            mail.text.contains("Withheld as disputed: $15.00"),
            "{}",
            mail.text
        );
        assert!(
            mail.text.contains("Note: <script>alert(1)</script>"),
            "{}",
            mail.text
        );
        assert!(!mail.text.contains("Dispute reason"), "{}", mail.text);
        assert!(!mail.text.contains("SECRET-INTERNAL"), "{}", mail.text);
        let html = mail.html.unwrap();
        assert!(
            html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
            "{html}"
        );
        assert!(!html.contains("<script>"), "{html}");

        let blank = remittance(&Remittance {
            to: "ar@acme.example",
            reply_to: None,
            kind: "bank",
            company: "Quarry",
            vendor: "Acme",
            amount_cents: 8500,
            method: "ach",
            on: chrono::NaiveDate::from_ymd_opt(2027, 1, 20).unwrap(),
            invoice: Invoice {
                number: "INV-9".into(),
                date: chrono::NaiveDate::from_ymd_opt(2027, 1, 2).unwrap(),
                paid_cents: 8500,
                invoiced_cents: 10000,
                credits: Vec::new(),
                dispute: Some((1500, None)),
            },
            other_invoices: Vec::new(),
            bill_memo: None,
            bank_memo: None,
            card_last_four: None,
            reference: None,
            portal_address: None,
        });
        assert!(blank.text.contains("Withheld as disputed: $15.00"));
        assert!(!blank.text.contains("Note:"));
        assert!(!blank.text.contains("Dispute reason"));
    }

    #[test]
    fn a_message_notice_names_the_company_and_leaves_the_words_out() {
        let sentinel = "VENDOR-ONLY-BODY <b>no</b>";
        let mail = portal_message_notice(&PortalMessageNotice {
            to: "pat@quarry.example",
            company: "Quarry & Sons",
            vendor: "Acme <Supply>",
            invoice_number: "INV-9",
            sign_in_page: "https://vendors.example.com/portal/sign-in",
            from_name: "Quarry Payables",
            reply_to: Some("ap@quarry.example"),
        });
        assert!(!mail.text.contains(sentinel), "{}", mail.text);
        let html = mail.html.unwrap();
        assert!(!html.contains(sentinel), "{html}");
        assert!(html.contains("Quarry &amp; Sons"), "{html}");
        assert!(html.contains("Acme &lt;Supply&gt;"), "{html}");
        assert!(
            mail.text
                .contains("https://vendors.example.com/portal/sign-in")
        );
        assert!(!mail.text.contains("#token="));
        assert!(!html.contains("#token="));
        assert_eq!(mail.subject, "Quarry & Sons sent you a message");
        assert_eq!(mail.from_name.as_deref(), Some("Quarry Payables"));
        assert_eq!(mail.reply_to.as_deref(), Some("ap@quarry.example"));
    }
}
