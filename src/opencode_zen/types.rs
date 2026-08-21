//! OpenCode Zen billing snapshot + parsers for the workspace dashboard HTML.
//!
//! Zen has no public JSON endpoint for its pay-as-you-go balance (feature
//! request: anomalyco/opencode#10448); the server-side source is the billing
//! page the web console renders. The page embeds the data twice:
//!
//!   * a SolidStart flight/hydration script whose assignments carry plain
//!     `key:value` fields — observed layout puts them ~700 bytes after the
//!     `billing.get["<ws>"]"` anchor, either loose (`…,balance:N,…`) or inside
//!     a serialized object, depending on deploy;
//!   * rendered `<span data-slot="billing-*">` elements.
//!
//! Two independent parse layers cover both, tried in order:
//!   1. [`parse_field_region`] — anchored field scan. Anchoring matters: the
//!      page is one giant script and other components may someday ship their
//!      own `balance:` fields, so only text after the `billing.get[` anchor
//!      is trusted.
//!   2. [`parse_data_slot`] — the rendered elements, so a pure markup change
//!      alone cannot break us.
//!
//! Units differ per field, learned from a live capture (2026-08): `balance`,
//! `monthlyUsage` and payment `amount`s are billing units where
//! 1 USD == 100,000,000 units ([`BILLING_UNITS_PER_DOLLAR`]), while
//! `reloadAmount`/`reloadTrigger` are plain dollars. A missing field is legal
//! (`monthlyLimit:null` on most accounts), but a missing or unparsable
//! **balance** is schema drift and surfaces as [`AppError::Schema`], never a
//! confident $0.00.

use crate::error::{AppError, Result};

/// One US dollar expressed in Zen billing units.
pub const BILLING_UNITS_PER_DOLLAR: f64 = 100_000_000.0;

/// Anchor proving the page really is a Zen billing payload.
const BILLING_ANCHOR: &str = "billing.get[";

/// Pay-as-you-go billing state for one workspace, in dollars.
#[derive(Debug, Clone, PartialEq)]
pub struct Billing {
    /// Remaining prepaid balance.
    pub balance: f64,
    /// Optional self-imposed monthly spend limit from the dashboard.
    pub monthly_limit: Option<f64>,
    pub monthly_usage: Option<f64>,
    /// Auto-reload (top-up) switch on the dashboard.
    pub auto_reload: bool,
    pub reload_amount: Option<f64>,
    /// Reload fires once the balance drops below this (plain dollars).
    pub reload_trigger: Option<f64>,
    /// Most recent non-refunded top-up payment, if any.
    pub last_payment: Option<f64>,
}

impl Eq for Billing {}

/// Parse a rendered billing page into a [`Billing`].
pub fn parse_billing(html: &str) -> Result<Billing> {
    let mut data = parse_field_region(html)
        .or_else(|| parse_data_slot(html))
        .ok_or_else(|| {
            AppError::Schema(
                "OpenCode Zen: could not parse balance/monthlyLimit/monthlyUsage \
                 from the billing page"
                    .into(),
            )
        })?;
    if data.last_payment.is_none() {
        data.last_payment = parse_data_slot_payment(html);
    }
    Ok(data)
}

// ---------------------------------------------------------------------------
// Layer 1 — anchored field scan over the embedded data script
// ---------------------------------------------------------------------------

fn parse_field_region(html: &str) -> Option<Billing> {
    let anchor_end = find(html.as_bytes(), 0, BILLING_ANCHOR.as_bytes())? + BILLING_ANCHOR.len();
    let region = &html[anchor_end.min(html.len())..];

    // Required: without it the page tells us nothing we may render.
    let balance_units = field_number(region, "balance")?;
    if !balance_units.is_finite() || balance_units < 0.0 {
        return None;
    }
    let optional_units = |name: &str| -> Option<f64> {
        field_number(region, name)
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| value / BILLING_UNITS_PER_DOLLAR)
    };
    Some(Billing {
        balance: balance_units / BILLING_UNITS_PER_DOLLAR,
        monthly_limit: optional_units("monthlyLimit"),
        monthly_usage: optional_units("monthlyUsage"),
        auto_reload: reload_flag(region),
        // Observed as raw dollars ("reloadAmount:20"), unlike balance/usage.
        reload_amount: field_number(region, "reloadAmount")
            .filter(|value| value.is_finite() && *value >= 0.0),
        reload_trigger: field_number(region, "reloadTrigger")
            .filter(|value| value.is_finite() && *value >= 0.0),
        last_payment: parse_last_payment(region),
    })
}

/// `reload:` is `null` when disabled and otherwise a boolean, number or
/// configured object depending on deploy — anything non-null counts as on.
fn reload_flag(region: &str) -> bool {
    flag_field(region, "reload").unwrap_or(false)
        || field_number(region, "reload").is_some_and(|value| value != 0.0)
        || raw_value_starts_grouping(region, "reload")
}

/// First `\b<name>\b\s*:\s*(-?\d+(\.\d+)?)` — signed decimal, no grouping.
fn field_number(haystack: &str, name: &str) -> Option<f64> {
    let bytes = haystack.as_bytes();
    let needle = name.as_bytes();
    let mut from = 0;
    while let Some(start) = find(bytes, from, needle) {
        from = start + 1;
        if start > 0 && is_word(bytes[start - 1]) {
            continue;
        }
        let cursor = skip_ws(bytes, start + needle.len());
        if get(bytes, cursor) != Some(b':') {
            continue;
        }
        let value_at = skip_ws(bytes, cursor + 1);
        let negative = get(bytes, value_at) == Some(b'-');
        let digits_at = if negative { value_at + 1 } else { value_at };
        let Some((mut value, end)) = parse_plain_number(bytes, digits_at) else {
            continue;
        };
        if negative {
            value = -value;
        } else if end < bytes.len() && is_word(bytes[end]) {
            // Trailing `\b` guard: `balance:12x` is not a number.
            continue;
        }
        return Some(value);
    }
    None
}

/// `\b<name>\s*:\s*` followed by a literal among `!0/true/!1/false/null`.
fn flag_field(haystack: &str, name: &str) -> Option<bool> {
    let bytes = haystack.as_bytes();
    let needle = name.as_bytes();
    let mut from = 0;
    while let Some(start) = find(bytes, from, needle) {
        from = start + 1;
        if start > 0 && is_word(bytes[start - 1]) {
            continue;
        }
        let cursor = skip_ws(bytes, start + needle.len());
        if get(bytes, cursor) != Some(b':') {
            continue;
        }
        let value_at = skip_ws(bytes, cursor + 1);
        if starts_with(bytes, value_at, b"!0") || starts_with(bytes, value_at, b"true") {
            return Some(true);
        }
        if starts_with(bytes, value_at, b"!1") || starts_with(bytes, value_at, b"false") {
            return Some(false);
        }
        if starts_with(bytes, value_at, b"null") {
            return Some(false);
        }
    }
    None
}

/// True when `<name>:` is immediately followed by `{` or `[` — a configured
/// object counts as an enabled switch.
fn raw_value_starts_grouping(haystack: &str, name: &str) -> bool {
    let bytes = haystack.as_bytes();
    let needle = name.as_bytes();
    let mut from = 0;
    while let Some(start) = find(bytes, from, needle) {
        from = start + 1;
        if start > 0 && is_word(bytes[start - 1]) {
            continue;
        }
        let cursor = skip_ws(bytes, start + needle.len());
        if get(bytes, cursor) != Some(b':') {
            continue;
        }
        let value_at = skip_ws(bytes, cursor + 1);
        if matches!(get(bytes, value_at), Some(b'{') | Some(b'[')) {
            return true;
        }
    }
    false
}

/// Newest-first payment records follow the `payment.list` anchor:
/// `{id:"pay_…",workspaceID:…,amount:2000000000,timeRefunded:null,…},$R[42]={…}`.
/// The first entry whose `timeRefunded` is null wins.
fn parse_last_payment(region: &str) -> Option<f64> {
    const PAYMENT_ANCHOR: &str = "payment.list[";
    let bytes = region.as_bytes();
    let anchor_end = find(bytes, 0, PAYMENT_ANCHOR.as_bytes())? + PAYMENT_ANCHOR.len();
    let mut scan = anchor_end;

    while let Some(amount_at_rel) = find(bytes, scan, b"amount:") {
        let value_at = skip_ws(bytes, amount_at_rel + b"amount:".len());
        let Some((units, after_value)) = parse_plain_number(bytes, value_at) else {
            scan = amount_at_rel + 7;
            continue;
        };
        // Refund marker lives a few fields later within the same record.
        let record_end = find(bytes, after_value, b"},$R").unwrap_or(bytes.len());
        let refunded = find(bytes, after_value, b"timeRefunded:")
            .filter(|position| *position < record_end)
            .map(|position| {
                let value_at = skip_ws(bytes, position + b"timeRefunded:".len());
                !starts_with(bytes, value_at, b"null")
                    && !matches!(get(bytes, value_at), Some(b',') | Some(b'}'))
            })
            .unwrap_or(false);

        if !refunded && units.is_finite() && units > 0.0 {
            return Some(units / BILLING_UNITS_PER_DOLLAR);
        }
        scan = after_value;
    }
    None
}

// ---------------------------------------------------------------------------
// Layer 2 — rendered data-slot elements (display dollars, comma grouped)
// ---------------------------------------------------------------------------

fn parse_data_slot(html: &str) -> Option<Billing> {
    let mut balance = None;
    let mut monthly_limit = None;
    let mut monthly_usage = None;

    for segment in html.split("data-slot=\"billing-item\"").skip(1) {
        let Some(label) = between(segment, "data-slot=\"billing-label\">", '<') else {
            continue;
        };
        let Some(value) = display_dollar_value(segment) else {
            continue;
        };
        let label = label.trim().to_ascii_lowercase();
        // Rendered UI text is already dollars for every field.
        if label.contains("balance") && balance.is_none() {
            balance = Some(value);
        } else if label.contains("monthly") && label.contains("limit") && monthly_limit.is_none() {
            monthly_limit = Some(value);
        } else if label.contains("monthly") && label.contains("usage") && monthly_usage.is_none() {
            monthly_usage = Some(value);
        }
    }

    Some(Billing {
        balance: balance?,
        monthly_limit,
        monthly_usage,
        auto_reload: false,
        reload_amount: None,
        reload_trigger: None,
        last_payment: None,
    })
}

/// First `$?\d+(,\d{3})*(\.\d+)?` after a rendered value tag, in dollars.
fn display_dollar_value(segment: &str) -> Option<f64> {
    const MARKER: &str = "data-slot=\"billing-value\">";
    let rest = &segment[find(segment.as_bytes(), 0, MARKER.as_bytes())? + MARKER.len()..];
    let bytes = rest.as_bytes();
    let mut cursor = 0;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'$' => {
                cursor += 1;
                break;
            }
            b'0'..=b'9' => break,
            _ => cursor += 1,
        }
    }
    let (value, _) = parse_comma_number(bytes, cursor)?;
    Some(value)
}

/// Rendered payments table fallback: first non-refunded
/// `<td data-slot="payment-amount">$25.50</td>` cell.
fn parse_data_slot_payment(html: &str) -> Option<f64> {
    // Scope to the payments table when present.
    let scope: &str = match html.find(r#"data-slot="payments-table-element""#) {
        Some(marker) => {
            let start = html[..marker].rfind("<table").unwrap_or(0);
            let end = html[marker..]
                .find("</table>")
                .map(|rel| marker + rel + "</table>".len())
                .unwrap_or(html.len());
            &html[start..end]
        }
        None => html,
    };

    let mut scan = 0;
    while let Some(cell_start) = find(scope.as_bytes(), scan, b"<td") {
        let attrs_end = find(scope.as_bytes(), cell_start, b">")?;
        let attrs = &scope[cell_start..attrs_end];
        let inner_start = attrs_end + 1;
        let inner_end = find(scope.as_bytes(), inner_start, b"</td>")?;
        scan = inner_end + 1;

        if !attrs.contains(r#"data-slot="payment-amount""#)
            || attrs.contains(r#"data-refunded="true""#)
        {
            continue;
        }
        let scope_bytes = scope.as_bytes();
        let bytes = &scope_bytes[inner_start..inner_end];
        let mut cursor = 0;
        while cursor < bytes.len() {
            match bytes[cursor] {
                b'$' => {
                    cursor += 1;
                    break;
                }
                b'0'..=b'9' => break,
                _ => cursor += 1,
            }
        }
        if let Some((value, _)) = parse_comma_number(bytes, cursor)
            && value.is_finite()
            && value > 0.0
        {
            return Some(value);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Byte-level primitives
// ---------------------------------------------------------------------------

fn get(bytes: &[u8], index: usize) -> Option<u8> {
    bytes.get(index).copied()
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn skip_ws(bytes: &[u8], mut cursor: usize) -> usize {
    while matches!(
        get(bytes, cursor),
        Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')
    ) {
        cursor += 1;
    }
    cursor
}

fn starts_with(bytes: &[u8], at: usize, prefix: &[u8]) -> bool {
    bytes
        .get(at..at + prefix.len())
        .is_some_and(|slice| slice == prefix)
}

fn find(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || from > haystack.len() - needle.len() {
        return None;
    }
    (from..=haystack.len() - needle.len())
        .find(|&index| &haystack[index..index + needle.len()] == needle)
}

/// `\d+(\.\d+)?` — no sign, no grouping commas. Returns (value, end index).
fn parse_plain_number(bytes: &[u8], start: usize) -> Option<(f64, usize)> {
    let mut end = start;
    while matches!(get(bytes, end), Some(b'0'..=b'9')) {
        end += 1;
    }
    if end == start {
        return None;
    }
    if get(bytes, end) == Some(b'.') && matches!(get(bytes, end + 1), Some(b'0'..=b'9')) {
        end += 2;
        while matches!(get(bytes, end), Some(b'0'..=b'9')) {
            end += 1;
        }
    }
    let text = std::str::from_utf8(&bytes[start..end]).ok()?;
    text.parse().ok().map(|value| (value, end))
}

/// `\d+(,\d{3})*(\.\d+)?` — rendered amounts use thousands separators. The
/// leading group may be any length (`$1,234.56`); later groups must be exactly
/// three digits, so a malformed `12,34` parses its valid prefix (`12`) rather
/// than inflating to `1234` like a blind comma-strip would.
fn parse_comma_number(bytes: &[u8], start: usize) -> Option<(f64, usize)> {
    let mut end = start;
    while matches!(get(bytes, end), Some(b'0'..=b'9')) {
        end += 1;
    }
    if end == start {
        return None;
    }
    while get(bytes, end) == Some(b',') {
        let mut probe = end + 1;
        let mut count = 0;
        while matches!(get(bytes, probe), Some(b'0'..=b'9')) {
            probe += 1;
            count += 1;
        }
        // A trailing partial group ends the number before its comma…
        if count != 3 {
            break;
        }
        // …and so does a full group glued to more digits (`1,2345`).
        if matches!(get(bytes, probe), Some(b'0'..=b'9')) {
            break;
        }
        end = probe;
    }
    if get(bytes, end) == Some(b'.') && matches!(get(bytes, end + 1), Some(b'0'..=b'9')) {
        end += 2;
        while matches!(get(bytes, end), Some(b'0'..=b'9')) {
            end += 1;
        }
    }
    let cleaned: Vec<u8> = bytes[start..end]
        .iter()
        .copied()
        .filter(|byte| *byte != b',')
        .collect();
    let text = std::str::from_utf8(&cleaned).ok()?;
    text.parse().ok().map(|value| (value, end))
}

fn between<'a>(text: &'a str, marker: &str, terminator: char) -> Option<&'a str> {
    let start = find(text.as_bytes(), 0, marker.as_bytes())? + marker.len();
    let rel = text[start..].find(terminator)?;
    Some(&text[start..start + rel])
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: &str = "wrk_TEST00000000000000000000";

    /// Modeled on the live capture (2026-08): constructor-style fields after
    /// the anchor; balance/usage in billing units, reload config in dollars.
    fn live_shaped_page(balance: i64, limit: &str, usage: i64) -> String {
        format!(
            r#"<html><script>_$HY.r["x"]=$R[1]=$R[2]($R[3]={{p:0,s:0,f:0}});billing.get[\"{WS}\"]"]=$R[15]=$R[2]($R[16]={{p:0,s:0,f:0}});
            ($R[21]=(r,d)=>{{r.s(d)}});D("cus_X",{{customerID:"cus_X",balance:{balance},reload:null,reloadAmount:20,reloadAmountMin:10,reloadTrigger:5,reloadTriggerMin:5,monthlyLimit:{limit},monthlyUsage:{usage},extra:1}});</script></html>"#
        )
    }

    #[test]
    fn live_shaped_page_parses_with_correct_unit_conversions() {
        let page = live_shaped_page(1_998_122_776, "null", 703_896_216);
        let snap = parse_billing(&page).expect("parses");
        let expected = 1_998_122_776_f64 / BILLING_UNITS_PER_DOLLAR;
        assert!((snap.balance - expected).abs() < 1e-9, "{:?}", snap.balance);
        assert_eq!(snap.monthly_limit, None);
        assert!((snap.monthly_usage.unwrap() - 7.03896216).abs() < 1e-9);
        // Auto-reload is off (reload:null) but its configured values are
        // PLAIN DOLLARS — dividing these by 1e8 would be wrong.
        assert!(!snap.auto_reload);
        assert_eq!(snap.reload_amount, Some(20.0));
        assert_eq!(snap.reload_trigger, Some(5.0));
    }

    #[test]
    fn fields_inside_a_serialized_object_are_found_too() {
        let page = format!(
            r#"prefix billing.get[\"{WS}\"]"]=$R[15]=$R[2]($R[16]={{balance:1234000000,monthlyLimit:10000000000,monthlyUsage:0,reload:!0,reloadAmount:50,reloadTrigger:20}});"#
        );
        let snap = parse_billing(&page).expect("parses");
        assert!((snap.balance - 12.34).abs() < 1e-9);
        assert_eq!(snap.monthly_limit, Some(100.0));
        assert_eq!(snap.monthly_usage, Some(0.0));
        assert!(snap.auto_reload);
        assert_eq!(snap.reload_amount, Some(50.0));
        assert_eq!(snap.reload_trigger, Some(20.0));
    }

    #[test]
    fn missing_anchor_is_not_a_billing_page() {
        assert!(parse_billing("<html>a shop</html>").is_err());
        assert!(parse_billing("").is_err());
        // Anchor present but no balance field: schema drift, not $0.00.
        let page = format!(r#"billing.get[\"{WS}\"]"]={{p:0}}"#);
        assert!(parse_billing(&page).is_err());
    }

    #[test]
    fn anchor_guards_against_other_components_balance_fields() {
        // A decoy `balance:` BEFORE the billing anchor must be ignored.
        let page = format!(
            r#"other({{balance:999999999999}});billing.get[\"{WS}\"]"]=x({{balance:2000000000}})"#
        );
        let snap = parse_billing(&page).expect("parses");
        assert!((snap.balance - 20.0).abs() < 1e-9);
    }

    #[test]
    fn reload_enabled_shapes() {
        for (fragment, expected) in [
            ("reload:null,", false),
            ("reload:!1,", false),
            ("reload:false,", false),
            ("reload:!0,", true),
            ("reload:true,", true),
            ("reload:{trigger:5},", true),
        ] {
            let page = format!(
                r#"billing.get[\"{WS}\"]"]=({{balance:100000000,{fragment}monthlyUsage:0}})"#
            );
            assert_eq!(
                parse_billing(&page).expect("parses").auto_reload,
                expected,
                "{fragment}"
            );
        }
    }

    #[test]
    fn word_boundaries_guard_field_names() {
        let page = format!(
            r#"billing.get[\"{WS}\"]"]=({{timeBalance:9,balance:300000000,my_reload:1,reload:0,reloadAmountMin:99,reloadAmount:15}})"#
        );
        let snap = parse_billing(&page).expect("parses");
        assert!((snap.balance - 3.0).abs() < 1e-9);
        assert!(!snap.auto_reload); // reload:0 is falsy
        assert_eq!(snap.reload_amount, Some(15.0)); // not confused by …Min
    }

    #[test]
    fn payments_newest_first_skip_refunded_units_converted() {
        let page = format!(
            r#"<script>billing.get[\"{WS}\"]"]=({{balance:100000000}});
            payment.list[\"{WS}\"]"]=$R[34]=$R[2]($R[35]=new D($R[36]={{id:"pay_REF",amount:9000000000,timeRefunded:"2026-08-01T00:00:00.000Z"}}),$R[38]=new D($R[39]={{id:"pay_NEW",amount:500000000,timeRefunded:null,enrichment:null}}));</script>"#
        );
        let snap = parse_billing(&page).expect("parses");
        assert_eq!(snap.last_payment, Some(5.0));
    }

    #[test]
    fn all_refunded_payments_yield_none() {
        let page = format!(
            r#"<script>billing.get[\"{WS}\"]"]=({{balance:100000000}});
            payment.list[\"{WS}\"]"]=x([{{amount:9000000000,timeRefunded:"2026-08-01"}}]);</script>"#
        );
        assert_eq!(parse_billing(&page).expect("parses").last_payment, None);
    }

    #[test]
    fn data_slot_layer_reads_rendered_dollars() {
        let page = concat!(
            r#"<div data-slot="billing-item"><span data-slot="billing-label">Current Balance</span><span data-slot="billing-value">$12.34</span></div>"#,
            r#"<div data-slot="billing-item"><span data-slot="billing-label">Monthly Limit</span><span data-slot="billing-value">$100.00</span></div>"#,
            r#"<div data-slot="billing-item"><span data-slot="billing-label">Monthly Usage</span><span data-slot="billing-value">$1,234.56</span></div>"#,
        );
        let snap = parse_billing(page).expect("parses");
        assert!((snap.balance - 12.34).abs() < 1e-9);
        assert_eq!(snap.monthly_limit, Some(100.0));
        assert!((snap.monthly_usage.unwrap() - 1234.56).abs() < 1e-9);
    }

    #[test]
    fn data_slot_without_balance_label_is_not_enough() {
        let page = r#"<div data-slot="billing-item"><span data-slot="billing-label">Monthly Limit</span><span data-slot="billing-value">$100.00</span></div>"#;
        assert!(parse_billing(page).is_err());
    }

    #[test]
    fn data_slot_payments_table_skips_refunded_cells() {
        let page = concat!(
            r#"<script>billing.get["wsk"]="x";balance:100000000;</script>"#,
            r#"<table data-slot="payments-table-element">"#,
            r#"<tr><td data-slot="payment-amount" data-refunded="true">$40.00</td></tr>"#,
            r#"<tr><td class="x" data-slot="payment-amount">$25.50</td></tr>"#,
            "</table>",
        );
        assert_eq!(
            parse_billing(page).expect("parses").last_payment,
            Some(25.50)
        );
    }

    #[test]
    fn comma_number_parsing_matches_thousands_format() {
        assert_eq!(
            parse_comma_number(b"$1,234.56", 1).map(|(v, _)| v),
            Some(1234.56)
        );
        assert_eq!(parse_comma_number(b"100", 0).map(|(v, _)| v), Some(100.0));
        // A malformed trailing group parses its valid prefix instead of
        // inflating the amount.
        assert_eq!(parse_comma_number(b"12,34", 0).map(|(v, _)| v), Some(12.0));
        assert_eq!(parse_comma_number(b"1,2345", 0).map(|(v, _)| v), Some(1.0));
        assert_eq!(parse_comma_number(b"$,", 1).map(|(v, _)| v), None);
    }
}
