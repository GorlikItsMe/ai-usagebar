//! Fetch OpenCode Zen PAYG usage by scraping the workspace billing page.
//!
//! The request carries the user's session `auth` cookie, so error paths are
//! deliberately terse: neither response bodies nor reqwest error strings are
//! forwarded — a fixed status message goes to `.last_error` and the tooltip,
//! keeping the cookie and workspace id out of every rendered surface.

use std::fmt::Write as _;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::cache::{Cache, MAX_STALE, acquire_lock_async};
use crate::error::{AUTH_FAILURE_MESSAGE, AppError, Result};
use crate::vendor::{MAX_BODY_BYTES, read_body_capped};

use super::types::{Billing, parse_billing};

pub const BASE_URL: &str = "https://opencode.ai/workspace";

/// Longer than the JSON vendors' 60 s: each refresh pulls a full HTML page
/// from the web console, so the widget must not hammer it on every Waybar tick.
pub const SCRAPE_TTL: Duration = Duration::from_secs(300);

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_TIMEOUT: Duration = Duration::from_secs(15);
const SCHEMA_ERROR: &str = "OpenCode Zen billing page schema mismatch";
/// Fixed stand-in for every reqwest-produced error string: their `Display`
/// embeds the full request URL — and with it the workspace id.
const TRANSPORT_ERROR: &str = "OpenCode Zen billing page is unreachable";
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:148.0) Gecko/20100101 Firefox/148.0";

#[derive(Debug, Clone)]
pub struct Endpoints {
    pub billing: String,
}

impl Endpoints {
    /// Billing page for one workspace id (the segment of
    /// `opencode.ai/workspace/<id>/billing`).
    pub fn for_workspace(workspace_id: &str) -> Self {
        Self {
            billing: format!("{BASE_URL}/{workspace_id}/billing"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchOutcome {
    pub snapshot: Billing,
    pub stale: bool,
    pub last_error: Option<(u16, String)>,
    pub cache_age: Option<Duration>,
}

pub async fn fetch_snapshot(
    client: &reqwest::Client,
    workspace_id: &str,
    auth_cookie: &str,
    cache: &Cache,
    endpoints: &Endpoints,
    ttl: Duration,
) -> Result<FetchOutcome> {
    cache.ensure_dir()?;
    let _lock = acquire_lock_async(&cache.lock_path(), LOCK_TIMEOUT).await?;
    let target = target_key(workspace_id);

    if let Some(body) = cache.fresh_payload(ttl)?
        && let Ok(snapshot) = parse_cache(&body, &target)
    {
        return Ok(FetchOutcome {
            snapshot,
            stale: false,
            last_error: cache.read_last_error(),
            cache_age: cache.payload_age(),
        });
    }

    match fetch_live(client, &endpoints.billing, auth_cookie).await {
        Ok(snapshot) => {
            let body = serde_json::to_vec(&serde_json::json!({
                "target": target,
                "response": billing_repr(&snapshot),
            }))?;
            cache.write_payload(&body)?;
            Ok(FetchOutcome {
                snapshot,
                stale: false,
                last_error: None,
                cache_age: Some(Duration::ZERO),
            })
        }
        // reqwest's own error text embeds the full billing URL — workspace id
        // included — so network-class failures never propagate verbatim
        // (`read_body_capped` surfaces streaming errors as `Other`). Staying
        // transient means no `.last_error` write; stale cache still applies.
        Err(AppError::Transport(_) | AppError::Other(_)) => fallback_or_error(
            cache,
            None,
            &target,
            AppError::Transport(TRANSPORT_ERROR.to_string()),
        ),
        Err(AppError::Http { status, .. }) => {
            // Never forward the scraped body: it is untrusted markup fetched
            // with the session cookie, unlike the JSON vendors' API errors.
            let message = status_message(status).to_string();
            cache.mark_stale();
            cache.write_last_error(status, &message);
            fallback_or_error(
                cache,
                Some((status, message.clone())),
                &target,
                AppError::Http {
                    status,
                    body: message,
                },
            )
        }
        Err(AppError::Schema(_)) => {
            let message = SCHEMA_ERROR.to_string();
            cache.mark_stale();
            cache.write_last_error(0, &message);
            fallback_or_error(
                cache,
                Some((0, message.clone())),
                &target,
                AppError::Schema(message),
            )
        }
        Err(error) => fallback_or_error(cache, None, &target, error),
    }
}

async fn fetch_live(client: &reqwest::Client, url: &str, auth_cookie: &str) -> Result<Billing> {
    let response = tokio::time::timeout(
        HTTP_TIMEOUT,
        client
            .get(url)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, "text/html")
            .header(reqwest::header::COOKIE, format!("auth={auth_cookie}"))
            .send(),
    )
    .await
    .map_err(|_| AppError::Transport("OpenCode Zen request timed out".to_string()))??;

    let status = response.status();
    let body = read_body_capped(response, MAX_BODY_BYTES).await?;
    if !status.is_success() {
        return Err(AppError::Http {
            status: status.as_u16(),
            body: status_message(status.as_u16()).to_string(),
        });
    }

    parse_billing(&String::from_utf8_lossy(&body))
}

/// Stable, secret-free cache identity for the workspace. Only the SHA-256 of
/// the id is stored — never the id itself and never the billing URL (which
/// embeds it) — so switching workspaces fails closed while the cache file
/// stays free of account identifiers.
fn target_key(workspace_id: &str) -> String {
    let digest = Sha256::digest(workspace_id.as_bytes());
    let mut fingerprint = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(fingerprint, "{byte:02x}");
    }
    format!("opencode-zen|ws:{fingerprint}")
}

fn billing_repr(snapshot: &Billing) -> serde_json::Value {
    serde_json::json!({
        "balance": snapshot.balance,
        "monthly_limit": snapshot.monthly_limit,
        "monthly_usage": snapshot.monthly_usage,
        "auto_reload": snapshot.auto_reload,
        "reload_amount": snapshot.reload_amount,
        "reload_trigger": snapshot.reload_trigger,
        "last_payment": snapshot.last_payment,
    })
}

fn parse_cache(body: &[u8], target: &str) -> Result<Billing> {
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| AppError::Schema("OpenCode Zen cache is invalid".into()))?;
    if value.get("target").and_then(serde_json::Value::as_str) != Some(target) {
        return Err(AppError::Schema(
            "OpenCode Zen cache belongs to a different workspace".into(),
        ));
    }
    let response = value
        .get("response")
        .ok_or_else(|| AppError::Schema("OpenCode Zen cache is missing its response".into()))?;

    let money = |name: &str| -> Result<Option<f64>> {
        match response.get(name) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(value) => {
                let amount = value.as_f64().ok_or_else(|| {
                    AppError::Schema(format!("OpenCode Zen cache '{name}' is not numeric"))
                })?;
                if !amount.is_finite() || amount < 0.0 {
                    return Err(AppError::Schema(format!(
                        "OpenCode Zen cache '{name}' is not a valid amount"
                    )));
                }
                Ok(Some(amount))
            }
        }
    };
    Ok(Billing {
        balance: money("balance")?
            .ok_or_else(|| AppError::Schema("OpenCode Zen cache is missing its balance".into()))?,
        monthly_limit: money("monthly_limit")?,
        monthly_usage: money("monthly_usage")?,
        auto_reload: response
            .get("auto_reload")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| {
                AppError::Schema("OpenCode Zen cache is missing 'auto_reload'".into())
            })?,
        reload_amount: money("reload_amount")?,
        reload_trigger: money("reload_trigger")?,
        last_payment: money("last_payment")?,
    })
}

fn status_message(status: u16) -> &'static str {
    match status {
        // A dead `auth` cookie surfaces as 401 — this is the renewal hint.
        401 | 403 => AUTH_FAILURE_MESSAGE,
        429 => "OpenCode Zen billing page was rate limited",
        500..=599 => "OpenCode Zen service is temporarily unavailable",
        _ => "OpenCode Zen request failed",
    }
}

fn fallback_or_error(
    cache: &Cache,
    last_error: Option<(u16, String)>,
    target: &str,
    error: AppError,
) -> Result<FetchOutcome> {
    if let Some(outcome) = cached_outcome(cache, last_error, target)? {
        return Ok(outcome);
    }
    Err(error)
}

fn cached_outcome(
    cache: &Cache,
    last_error: Option<(u16, String)>,
    target: &str,
) -> Result<Option<FetchOutcome>> {
    let Some(body) = cache.fallback_payload(MAX_STALE)? else {
        return Ok(None);
    };
    let Ok(snapshot) = parse_cache(&body, target) else {
        return Ok(None);
    };
    Ok(Some(FetchOutcome {
        snapshot,
        stale: true,
        last_error: last_error.or_else(|| cache.read_last_error()),
        cache_age: cache.payload_age(),
    }))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::TempDir;

    use super::*;
    use crate::cache::Cache;

    const WS_ID: &str = "wrk_TESTWORKSPACE0000000000000";
    const COOKIE: &str = "test-cookie-value-do-not-leak";

    fn good_page() -> String {
        format!(
            r#"<script>billing.get[\"{WS_ID}\"]"]={{p:0,s:0,f:0}};D("x",{{balance:2000000000,reload:null,reloadAmount:20,reloadTrigger:5,monthlyLimit:null,monthlyUsage:700000000}});</script>"#
        )
    }

    fn cache_fixture() -> (TempDir, Cache) {
        let dir = TempDir::new().expect("temporary cache directory");
        let cache = Cache::at(dir.path().join("opencode-zen"));
        cache.ensure_dir().expect("cache directory");
        (dir, cache)
    }

    #[tokio::test]
    async fn scrapes_with_browser_headers_and_parses_dollars() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/workspace/wrk_X/billing")
            .match_header("cookie", format!("auth={COOKIE}").as_str())
            .match_header("accept", "text/html")
            .match_header("user-agent", mockito::Matcher::Any)
            .with_status(200)
            .with_body(good_page())
            .create_async()
            .await;
        let (_dir, cache) = cache_fixture();
        let endpoints = Endpoints {
            billing: format!("{}/workspace/wrk_X/billing", server.url()),
        };

        let output = fetch_snapshot(
            &reqwest::Client::new(),
            WS_ID,
            COOKIE,
            &cache,
            &endpoints,
            SCRAPE_TTL,
        )
        .await
        .expect("successful scrape");

        assert!((output.snapshot.balance - 20.0).abs() < 1e-9);
        assert!((output.snapshot.monthly_usage.unwrap() - 7.0).abs() < 1e-9);
        assert_eq!(output.snapshot.reload_amount, Some(20.0));
        assert!(!output.stale);
        assert!(output.last_error.is_none());
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn unauthorized_without_cache_returns_redacted_hint() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/workspace/wrk_X/billing")
            .with_status(401)
            .with_body("html containing nothing useful")
            .create_async()
            .await;
        let (_dir, cache) = cache_fixture();
        let endpoints = Endpoints {
            billing: format!("{}/workspace/wrk_X/billing", server.url()),
        };

        let error = fetch_snapshot(
            &reqwest::Client::new(),
            WS_ID,
            COOKIE,
            &cache,
            &endpoints,
            Duration::ZERO,
        )
        .await
        .expect_err("401 without a cache must fail");

        let rendered = error.to_string();
        assert!(rendered.contains("401"), "{rendered}");
        // The renewal hint, not the scraped body nor the cookie.
        assert!(rendered.contains("authentication rejected"), "{rendered}");
        assert!(!rendered.contains(COOKIE), "{rendered}");
    }

    #[tokio::test]
    async fn schema_drift_is_reported_without_leaking_secrets() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/workspace/wrk_X/billing")
            .with_status(200)
            .with_body("<html>a totally different app</html>")
            .create_async()
            .await;
        let (_dir, cache) = cache_fixture();
        let endpoints = Endpoints {
            billing: format!("{}/workspace/wrk_X/billing", server.url()),
        };

        let error = fetch_snapshot(
            &reqwest::Client::new(),
            WS_ID,
            COOKIE,
            &cache,
            &endpoints,
            Duration::ZERO,
        )
        .await
        .expect_err("unparsable page must fail");

        let rendered = error.to_string();
        assert!(rendered.contains("schema"), "{rendered}");
        assert!(!rendered.contains(COOKIE), "{rendered}");
        assert!(!rendered.contains(WS_ID), "{rendered}");
    }

    #[tokio::test]
    async fn transport_failure_is_terse_without_leaking_the_workspace_id() {
        let (_dir, cache) = cache_fixture();
        // Nothing listens here: connect-refused surfaces as reqwest's
        // URL-bearing Transport text before redaction.
        let endpoints = Endpoints {
            billing: format!("http://127.0.0.1:1/workspace/{WS_ID}/billing"),
        };

        let error = fetch_snapshot(
            &reqwest::Client::new(),
            WS_ID,
            COOKIE,
            &cache,
            &endpoints,
            Duration::ZERO,
        )
        .await
        .expect_err("dead endpoint without cache must fail");

        let rendered = error.to_string();
        assert!(rendered.contains("unreachable"), "{rendered}");
        assert!(!rendered.contains("127.0.0.1"), "{rendered}");
        assert!(!rendered.contains(WS_ID), "{rendered}");
        assert!(!rendered.contains(COOKIE), "{rendered}");
    }

    #[tokio::test]
    async fn transport_failure_serves_stale_cache_and_stays_transient() {
        let (_dir, cache) = cache_fixture();
        let seeded = serde_json::json!({
            "target": target_key(WS_ID),
            "response": billing_repr(&Billing {
                balance: 9.87,
                monthly_limit: None,
                monthly_usage: Some(1.0),
                auto_reload: false,
                reload_amount: None,
                reload_trigger: None,
                last_payment: None,
            }),
        });
        cache.write_payload(seeded.to_string().as_bytes()).unwrap();
        let endpoints = Endpoints {
            billing: format!("http://127.0.0.1:1/workspace/{WS_ID}/billing"),
        };

        let output = fetch_snapshot(
            &reqwest::Client::new(),
            WS_ID,
            COOKIE,
            &cache,
            &endpoints,
            Duration::ZERO,
        )
        .await
        .expect("stale fallback");

        assert!(output.stale);
        // Transient contract: transport failures never write `.last_error`.
        assert!(output.last_error.is_none());
        assert!((output.snapshot.balance - 9.87).abs() < 1e-9);
    }

    #[tokio::test]
    async fn fresh_cache_hit_avoids_the_network() {
        let server_url = "http://127.0.0.1:1"; // nothing listens here
        let (_dir, cache) = cache_fixture();
        let endpoints = Endpoints {
            billing: format!("{server_url}/workspace/wrk_X/billing"),
        };

        let seeded = serde_json::json!({
            "target": target_key(WS_ID),
            "response": billing_repr(&Billing {
                balance: 12.34,
                monthly_limit: Some(100.0),
                monthly_usage: Some(42.0),
                auto_reload: true,
                reload_amount: Some(50.0),
                reload_trigger: Some(20.0),
                last_payment: Some(50.0),
            }),
        });
        cache.write_payload(seeded.to_string().as_bytes()).unwrap();

        let output = fetch_snapshot(
            &reqwest::Client::new(),
            WS_ID,
            COOKIE,
            &cache,
            &endpoints,
            SCRAPE_TTL,
        )
        .await
        .unwrap();

        assert!(!output.stale);
        assert!((output.snapshot.balance - 12.34).abs() < 1e-9);
        assert!(output.snapshot.auto_reload);
    }

    #[tokio::test]
    async fn changing_workspace_never_reuses_the_cached_balance() {
        let mut server = mockito::Server::new_async().await;
        let first = server
            .mock("GET", "/workspace/wrk_A/billing")
            .with_status(200)
            .with_body(r#"billing.get["wrk_A"]"]=x({balance:100000000})"#)
            .expect(1)
            .create_async()
            .await;
        let second = server
            .mock("GET", "/workspace/wrk_B/billing")
            .with_status(200)
            .with_body(r#"billing.get["wrk_B"]"]=x({balance:700000000})"#)
            .expect(1)
            .create_async()
            .await;
        let (_dir, cache) = cache_fixture();

        fetch_snapshot(
            &reqwest::Client::new(),
            "wrk_A",
            COOKIE,
            &cache,
            &Endpoints {
                billing: format!("{}/workspace/wrk_A/billing", server.url()),
            },
            SCRAPE_TTL,
        )
        .await
        .unwrap();
        let switched = fetch_snapshot(
            &reqwest::Client::new(),
            "wrk_B",
            COOKIE,
            &cache,
            &Endpoints {
                billing: format!("{}/workspace/wrk_B/billing", server.url()),
            },
            SCRAPE_TTL,
        )
        .await
        .unwrap();

        assert!((switched.snapshot.balance - 7.0).abs() < 1e-9);
        first.assert_async().await;
        second.assert_async().await;

        // And the persisted payload never names either workspace in clear.
        let persisted = String::from_utf8(cache.maybe_payload().unwrap().unwrap()).unwrap();
        assert!(!persisted.contains("wrk_A"));
        assert!(!persisted.contains("wrk_B"));
    }

    #[tokio::test]
    async fn http_error_serves_stale_cache_with_last_error() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/workspace/wrk_X/billing")
            .with_status(200)
            .with_body(good_page())
            .create_async()
            .await;
        let (_dir, cache) = cache_fixture();
        let endpoints = Endpoints {
            billing: format!("{}/workspace/wrk_X/billing", server.url()),
        };
        fetch_snapshot(
            &reqwest::Client::new(),
            WS_ID,
            COOKIE,
            &cache,
            &endpoints,
            SCRAPE_TTL,
        )
        .await
        .unwrap();

        let flaky = server
            .mock("GET", "/workspace/wrk_X/billing")
            .with_status(503)
            .create_async()
            .await;
        let outcome = fetch_snapshot(
            &reqwest::Client::new(),
            WS_ID,
            COOKIE,
            &cache,
            &endpoints,
            Duration::ZERO,
        )
        .await
        .expect("stale fallback");

        assert!(outcome.stale);
        assert_eq!(
            outcome.last_error.as_ref().map(|(code, _)| *code),
            Some(503)
        );
        flaky.assert_async().await;
    }
}
