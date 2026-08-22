//! OpenCode Zen renderer — bar text + bordered Pango tooltip.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::format::{placeholders, substitute, updated_at_hm};
use crate::pacing::PaceSeverity;
use crate::pango::{color_span, escape, severity_color, severity_for};
use crate::theme::Theme;
use crate::tooltip::{Line as TooltipLine, render_bordered};
use crate::vendor::{RenderOpts, VendorOutcome};
use crate::waybar::{Class, WaybarOutput};

use super::fetch::FetchOutcome;
use super::types::Billing;

pub const DEFAULT_FORMAT: &str = "{oczen_balance}";
const PLAN: &str = "OpenCode Zen";
const UNAVAILABLE: &str = "—";

/// Warn-band floor when the dashboard has no monthly limit configured and the
/// config override is unset. Below [`crate::pango::severity_for`] bands this
/// is the only tunable knob a PAYG account needs.
pub const DEFAULT_LOW_BALANCE_WARN_USD: f64 = 5.0;

impl From<FetchOutcome> for VendorOutcome {
    fn from(outcome: FetchOutcome) -> Self {
        Self {
            snapshot: crate::usage::VendorSnapshot::OpenCodeZen(outcome.snapshot),
            stale: outcome.stale,
            last_error: outcome.last_error,
            cache_age: outcome.cache_age,
        }
    }
}

pub fn build_placeholders(snap: &Billing) -> HashMap<&'static str, String> {
    let balance = money(snap.balance);
    let optional = |value: Option<f64>| value.map(money).unwrap_or_else(|| UNAVAILABLE.into());
    let monthly_pct = match (snap.monthly_limit, snap.monthly_usage) {
        (Some(limit), Some(usage)) if limit > 0.0 => consumed_pct(usage, limit).to_string(),
        _ => UNAVAILABLE.to_string(),
    };

    placeholders([
        ("icon", "󰢗".to_string()),
        ("vendor_short", "oczen".to_string()),
        // Cross-vendor aliases — a prepaid balance has neither rate-limit
        // windows nor a denominator unless the user set a monthly limit, so
        // these percentages are structurally meaningless for this vendor.
        // Numeric for third-party formats; the native surfaces key off
        // `vendor_short` and hide the quota rows.
        ("session_pct", "0".to_string()),
        ("session_reset", UNAVAILABLE.to_string()),
        ("weekly_pct", "0".to_string()),
        ("weekly_reset", UNAVAILABLE.to_string()),
        // The one generic alias the native surfaces render as free text; it
        // carries the headline number (mirrors DeepSeek/OpenRouter).
        ("plan", format!("{PLAN} — {balance}")),
        ("oczen_plan", PLAN.to_string()),
        ("oczen_balance", balance),
        ("oczen_monthly_usage", optional(snap.monthly_usage)),
        ("oczen_monthly_limit", optional(snap.monthly_limit)),
        ("oczen_monthly_pct", monthly_pct),
        (
            "oczen_reload",
            if snap.auto_reload { "on" } else { "off" }.to_string(),
        ),
        ("oczen_reload_amount", optional(snap.reload_amount)),
        ("oczen_reload_trigger", optional(snap.reload_trigger)),
        ("oczen_last_payment", optional(snap.last_payment)),
        ("currency", "USD".to_string()),
    ])
}

fn money(value: f64) -> String {
    format!("${value:.2}")
}

/// Usage/limit as a clamped integer percent — shared by the bar severity,
/// the tooltip and the native TUI panel.
pub(crate) fn consumed_pct(usage: f64, limit: f64) -> i32 {
    ((usage / limit) * 100.0).round().clamp(0.0, 100.0) as i32
}

/// The auto-reload configuration as "$X below $Y" / "$X", or empty when the
/// dashboard reports no amounts — shared by the tooltip and the TUI panel.
pub(crate) fn reload_config(snap: &Billing) -> String {
    match (snap.reload_amount, snap.reload_trigger) {
        (Some(amount), Some(trigger)) => format!("{} below {}", money(amount), money(trigger)),
        (Some(amount), None) => money(amount),
        _ => String::new(),
    }
}

/// Severity from the dashboard's monthly limit when one is set, else from
/// absolute balance bands driven by `low_balance_warn_usd` (critical <$1,
/// warn below the threshold, mid <$20).
pub fn severity(snap: &Billing) -> PaceSeverity {
    severity_with_threshold(snap, DEFAULT_LOW_BALANCE_WARN_USD)
}

pub fn severity_with_threshold(snap: &Billing, low_balance_warn_usd: f64) -> PaceSeverity {
    if let (Some(limit), Some(usage)) = (snap.monthly_limit, snap.monthly_usage)
        && limit > 0.0
    {
        return severity_for(consumed_pct(usage, limit));
    }
    let warn = low_balance_warn_usd.max(0.0);
    if snap.balance < 1.0 {
        PaceSeverity::Critical
    } else if snap.balance < warn {
        PaceSeverity::High
    } else if snap.balance < 20.0 {
        PaceSeverity::Mid
    } else {
        PaceSeverity::Low
    }
}

pub fn render(
    outcome: &VendorOutcome,
    snap: &Billing,
    theme: &Theme,
    opts: &RenderOpts,
    now: DateTime<Utc>,
) -> WaybarOutput {
    render_with_threshold(
        outcome,
        snap,
        theme,
        opts,
        now,
        DEFAULT_LOW_BALANCE_WARN_USD,
    )
}

/// Widget entry point carrying the `[opencode-zen] low_balance_warn_usd`
/// config so the no-limit severity bands follow the user's threshold.
pub fn render_with_threshold(
    outcome: &VendorOutcome,
    snap: &Billing,
    theme: &Theme,
    opts: &RenderOpts,
    now: DateTime<Utc>,
    low_balance_warn_usd: f64,
) -> WaybarOutput {
    let sev = severity_with_threshold(snap, low_balance_warn_usd);
    let format = opts.format.as_deref().unwrap_or(DEFAULT_FORMAT);
    let values = build_placeholders(snap);

    let mut text = substitute(format, &values);
    if outcome.stale {
        text.push_str(" ⏸");
    }
    let icon_prefix = match opts.icon.as_deref() {
        Some(icon) if !icon.is_empty() => format!("{} ", escape(icon)),
        _ => String::new(),
    };
    let bar_text = color_span(severity_color(sev, theme), &format!("{icon_prefix}{text}"));

    let tooltip = opts
        .tooltip_format
        .as_deref()
        .map(|format| substitute(format, &values))
        .unwrap_or_else(|| {
            render_tooltip(
                snap,
                outcome.stale,
                outcome.last_error.as_ref(),
                outcome.cache_age,
                theme,
                now,
            )
        });

    WaybarOutput {
        text: bar_text,
        tooltip,
        class: Class::from(sev),
    }
}

fn render_tooltip(
    snap: &Billing,
    stale: bool,
    last_error: Option<&(u16, String)>,
    cache_age: Option<Duration>,
    theme: &Theme,
    now: DateTime<Utc>,
) -> String {
    let blue = &theme.blue;
    let dim = &theme.dim;
    let fg = &theme.fg;
    let green = &theme.green;
    let color = severity_color(severity(snap), theme);
    let mut lines = vec![
        TooltipLine::Center(format!(
            "<span font_weight='bold' foreground='{blue}'>{}</span>",
            escape(PLAN)
        )),
        TooltipLine::Sep,
        TooltipLine::Body(String::new()),
        TooltipLine::Body(format!(" <span foreground='{fg}'>  󰢗  Balance</span>")),
        TooltipLine::Body(format!(
            "   <span font_weight='bold' foreground='{color}'>{}</span>",
            escape(&money(snap.balance))
        )),
    ];

    if let Some(usage) = snap.monthly_usage {
        match snap.monthly_limit.filter(|limit| *limit > 0.0) {
            Some(limit) => lines.push(TooltipLine::Body(format!(
                " <span foreground='{dim}'>     spent {} of {} · {} left</span>",
                escape(&money(usage)),
                escape(&money(limit)),
                escape(&money((limit - usage).max(0.0))),
            ))),
            None => lines.push(TooltipLine::Body(format!(
                " <span foreground='{dim}'>     spent {} this month</span>",
                escape(&money(usage)),
            ))),
        }
    }

    if snap.auto_reload {
        let config = reload_config(snap);
        let detail = if config.is_empty() {
            String::new()
        } else {
            format!(" — {config}")
        };
        lines.push(TooltipLine::Body(format!(
            " <span foreground='{green}'>  ↻  Auto-reload on{}</span>",
            escape(&detail),
        )));
    }

    if let Some(payment) = snap.last_payment {
        lines.push(TooltipLine::Body(format!(
            " <span foreground='{dim}'>  󰄬  Last top-up {}</span>",
            escape(&money(payment)),
        )));
    }

    if stale {
        lines.push(TooltipLine::Body(String::new()));
        lines.push(TooltipLine::Body(format!(
            " <span foreground='{}'>  ⏸  Showing cached data</span>",
            theme.orange
        )));
    }

    if let Some((code, message)) = last_error
        && *code != 0
    {
        let (icon, ecolor) = if *code >= 500 {
            ("󰅚", theme.red.as_str())
        } else {
            ("󰀪", theme.orange.as_str())
        };
        lines.push(TooltipLine::Body(String::new()));
        lines.push(TooltipLine::Sep);
        lines.push(TooltipLine::Body(format!(
            " <span foreground='{ecolor}'>  {icon}  HTTP {code}: {}</span>",
            escape(message)
        )));
        if matches!(*code, 401 | 403) {
            lines.push(TooltipLine::Body(format!(
                "     <span foreground='{dim}'>the auth cookie may have expired — re-copy it \
                 from opencode.ai into [opencode-zen]</span>"
            )));
        }
    }

    lines.push(TooltipLine::Body(String::new()));
    lines.push(TooltipLine::Sep);
    lines.push(TooltipLine::Body(format!(
        " <span foreground='{dim}'>  󰅐  Updated {}</span>",
        updated_at_hm(now, cache_age)
    )));
    render_bordered(&lines, theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Billing {
        Billing {
            balance: 12.34,
            monthly_limit: None,
            monthly_usage: Some(7.04),
            auto_reload: false,
            reload_amount: Some(20.0),
            reload_trigger: Some(5.0),
            last_payment: Some(50.0),
        }
    }

    fn outcome(snap: Billing) -> VendorOutcome {
        VendorOutcome {
            snapshot: crate::usage::VendorSnapshot::OpenCodeZen(snap.clone()),
            stale: false,
            last_error: None,
            cache_age: Some(Duration::from_secs(10)),
        }
    }

    fn opts() -> RenderOpts {
        RenderOpts {
            format: None,
            tooltip_format: None,
            icon: None,
            pace_tolerance: 5,
            format_pace_color: false,
            tooltip_pace_pts: false,
        }
    }

    #[test]
    fn default_render_shows_balance() {
        let snap = sample();
        let out = render(
            &outcome(snap.clone()),
            &snap,
            &Theme::default(),
            &opts(),
            Utc::now(),
        );
        assert!(out.text.contains("$12.34"), "{}", out.text);
        assert!(out.tooltip.contains("Balance"));
        assert!(out.tooltip.contains("$12.34"));
    }

    #[test]
    fn tooltip_carries_spend_reload_and_topup() {
        let mut snap = sample();
        snap.monthly_limit = Some(100.0);
        snap.auto_reload = true;
        let out = render(
            &outcome(snap.clone()),
            &snap,
            &Theme::default(),
            &opts(),
            Utc::now(),
        );
        assert!(out.tooltip.contains("$7.04 of $100.00"), "{}", out.tooltip);
        assert!(out.tooltip.contains("Auto-reload on — $20.00 below $5.00"));
        assert!(out.tooltip.contains("Last top-up $50.00"));

        // Reload off / payment unknown → those rows stay quiet.
        let quiet = Billing {
            auto_reload: false,
            last_payment: None,
            ..sample()
        };
        let out = render(
            &outcome(quiet.clone()),
            &quiet,
            &Theme::default(),
            &opts(),
            Utc::now(),
        );
        assert!(!out.tooltip.contains("Auto-reload"));
        assert!(!out.tooltip.contains("Last top-up"));
    }

    #[test]
    fn auth_error_tooltip_hints_cookie_renewal_without_leaking_it() {
        let snap = sample();
        let mut out = outcome(snap.clone());
        out.last_error = Some((401, "authentication rejected".into()));
        let rendered = render(&out, &snap, &Theme::default(), &opts(), Utc::now());
        assert!(rendered.tooltip.contains("HTTP 401"));
        assert!(rendered.tooltip.contains("auth cookie may have expired"));
    }

    #[test]
    fn stale_appends_pause_and_cached_row() {
        let snap = sample();
        let mut out = outcome(snap.clone());
        out.stale = true;
        let rendered = render(&out, &snap, &Theme::default(), &opts(), Utc::now());
        assert!(rendered.text.contains("⏸"));
        assert!(rendered.tooltip.contains("Showing cached data"));
    }

    #[test]
    fn severity_uses_monthly_limit_when_present() {
        let mut snap = sample();
        snap.monthly_limit = Some(10.0);
        snap.monthly_usage = Some(9.5); // 95% spent → critical-ish band
        assert_eq!(severity_with_threshold(&snap, 5.0), PaceSeverity::Critical);
        snap.monthly_usage = Some(1.0); // 10% → low
        assert_eq!(severity_with_threshold(&snap, 5.0), PaceSeverity::Low);
    }

    #[test]
    fn severity_bands_follow_the_configured_warn_threshold() {
        let mut snap = sample();
        snap.monthly_limit = None;
        snap.balance = 4.0;
        assert_eq!(severity_with_threshold(&snap, 5.0), PaceSeverity::High);
        assert_eq!(severity_with_threshold(&snap, 2.0), PaceSeverity::Mid);
        snap.balance = 0.50;
        assert_eq!(severity_with_threshold(&snap, 2.0), PaceSeverity::Critical);
        snap.balance = 25.0;
        assert_eq!(severity_with_threshold(&snap, 2.0), PaceSeverity::Low);
    }

    #[test]
    fn plan_alias_carries_the_headline_number() {
        let values = build_placeholders(&sample());
        assert_eq!(values["plan"], "OpenCode Zen — $12.34");
        assert_eq!(values["vendor_short"], "oczen");
        assert_eq!(values["oczen_monthly_limit"], "—");
        assert_eq!(values["oczen_monthly_pct"], "—");
        assert_eq!(values["oczen_reload"], "off");
        assert_eq!(values["oczen_last_payment"], "$50.00");
    }

    // The prefix both native surfaces request verbatim — see the FORMAT
    // constants in gnome-extension/marker-logic.js and macos/…menubar.swift.
    #[test]
    fn desktop_format_header_shows_balance() {
        let values = build_placeholders(&sample());
        let out = substitute(
            "{plan};;{session_pct};;{session_reset};;{weekly_pct};;{weekly_reset}",
            &values,
        );
        let fields: Vec<&str> = out.split(";;").collect();
        assert_eq!(fields[0], "OpenCode Zen — $12.34");
        // Meaningless quota aliases stay numeric-but-inert, like DeepSeek's.
        assert_eq!(fields[1], "0");
    }
}
