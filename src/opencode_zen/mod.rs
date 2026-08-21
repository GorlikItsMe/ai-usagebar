//! OpenCode Zen pay-as-you-go balance, scraped from the workspace billing page.
//!
//! Unlike every other vendor here, Zen's PAYG balance has no JSON endpoint
//! (feature request: anomalyco/opencode#10448). The only server-side source is
//! the billing page the web console renders, so this vendor sends the user's
//! session `auth` cookie to `opencode.ai/workspace/<id>/billing` and parses
//! the embedded SolidStart SSR payload. See `types.rs` for the parser layers.

pub mod fetch;
pub mod types;
pub mod vendor;

pub use fetch::fetch_snapshot;
