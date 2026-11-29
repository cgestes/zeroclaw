//! Pure logic: turn tool arguments into a Slack Block Kit `home` view.
//! No wasm dependencies, so `cargo test` covers it natively.

use serde::Deserialize;
use serde_json::{json, Value};

/// Slack limits (https://api.slack.com/reference/block-kit/blocks).
pub const MAX_BLOCKS: usize = 100;
pub const MAX_SECTION_TEXT: usize = 3000;
pub const MAX_HEADER_TEXT: usize = 150;
pub const MAX_ITEMS_PER_SECTION: usize = 50;

/// Public (non-secret) operator config, delivered under `__config`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HomeConfig {
    /// User the tab is published for when the caller gives none.
    pub default_user_id: Option<String>,
    /// Slack user IDs that may be targeted besides `default_user_id`.
    /// Empty means only `default_user_id`: targets are closed by default.
    pub allowed_user_ids: Vec<String>,
    /// Header shown at the top of the tab.
    pub title: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub title: String,
    #[serde(default)]
    pub items: Vec<String>,
    /// Shown when `items` is empty.
    #[serde(default)]
    pub empty_text: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PublishArgs {
    #[serde(default)]
    pub user_id: Option<String>,
    pub sections: Vec<Section>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(rename = "__config", default)]
    pub config: HomeConfig,
}

/// Escape the three characters Slack mrkdwn treats as control characters.
pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Resolve and authorize the target user.
pub fn resolve_user(args: &PublishArgs) -> Result<String, String> {
    let user = args
        .user_id
        .clone()
        .filter(|u| !u.trim().is_empty())
        .or_else(|| args.config.default_user_id.clone())
        .ok_or_else(|| "no user_id given and no default_user_id configured".to_string())?;
    let user = user.trim().to_string();
    if !user.chars().all(|c| c.is_ascii_alphanumeric()) || user.is_empty() {
        return Err(format!("invalid Slack user id: {user:?}"));
    }
    let config = &args.config;
    let allowed = config.default_user_id.as_deref().map(str::trim) == Some(user.as_str())
        || config.allowed_user_ids.iter().any(|a| a.trim() == user);
    if !allowed {
        return Err(format!(
            "user {user} is neither default_user_id nor in allowed_user_ids"
        ));
    }
    Ok(user)
}

/// Build the `view` object for `views.publish`.
pub fn build_view(args: &PublishArgs) -> Value {
    let title = args.config.title.clone().unwrap_or_else(|| "luc 🦀".to_string());
    let mut blocks: Vec<Value> = vec![json!({
        "type": "header",
        "text": { "type": "plain_text", "text": truncate(&title, MAX_HEADER_TEXT), "emoji": true }
    })];
    if let Some(ts) = &args.updated_at {
        blocks.push(json!({
            "type": "context",
            "elements": [{ "type": "mrkdwn", "text": format!("Last updated: {}", escape(ts)) }]
        }));
    }

    for section in &args.sections {
        // header + divider + body = up to 3 blocks; keep one slot for the overflow notice
        if blocks.len() + 3 > MAX_BLOCKS - 1 {
            blocks.push(json!({
                "type": "context",
                "elements": [{ "type": "mrkdwn", "text": "_More sections omitted (Slack 100-block limit)._" }]
            }));
            break;
        }
        blocks.push(json!({ "type": "divider" }));
        blocks.push(json!({
            "type": "header",
            "text": { "type": "plain_text", "text": truncate(&section.title, MAX_HEADER_TEXT), "emoji": true }
        }));
        let body = if section.items.is_empty() {
            format!("_{}_", escape(section.empty_text.as_deref().unwrap_or("Nothing here yet.")))
        } else {
            let mut lines: Vec<String> = section
                .items
                .iter()
                .take(MAX_ITEMS_PER_SECTION)
                .map(|i| format!("• {}", escape(i)))
                .collect();
            if section.items.len() > MAX_ITEMS_PER_SECTION {
                lines.push(format!("_…and {} more_", section.items.len() - MAX_ITEMS_PER_SECTION));
            }
            lines.join("\n")
        };
        blocks.push(json!({
            "type": "section",
            "text": { "type": "mrkdwn", "text": truncate(&body, MAX_SECTION_TEXT) }
        }));
    }

    json!({ "type": "home", "blocks": blocks })
}

/// Full request body for `views.publish`.
pub fn publish_body(user_id: &str, args: &PublishArgs) -> Value {
    json!({ "user_id": user_id, "view": build_view(args) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> PublishArgs {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn default_user_and_allowlist() {
        let a = args(json!({
            "sections": [],
            "__config": { "default_user_id": "U123", "allowed_user_ids": ["U123"] }
        }));
        assert_eq!(resolve_user(&a).unwrap(), "U123");

        let b = args(json!({
            "user_id": "U999", "sections": [],
            "__config": { "allowed_user_ids": ["U123"] }
        }));
        assert!(resolve_user(&b).is_err());
    }

    #[test]
    fn rejects_missing_or_bad_user() {
        assert!(resolve_user(&args(json!({ "sections": [] }))).is_err());
        assert!(resolve_user(&args(json!({ "user_id": "U1 x", "sections": [] }))).is_err());
    }

    #[test]
    fn targets_are_closed_by_default() {
        // No allowlist and no default: nobody can be targeted.
        let a = args(json!({ "user_id": "U1", "sections": [] }));
        assert!(resolve_user(&a).is_err());
        // No allowlist: only the default user.
        let config = json!({ "default_user_id": "U123" });
        let own = args(json!({ "user_id": "U123", "sections": [], "__config": config }));
        assert_eq!(resolve_user(&own).unwrap(), "U123");
        let other = args(json!({ "user_id": "U0OTHER", "sections": [], "__config": config }));
        assert!(resolve_user(&other).is_err());
        // An allowlist adds to the default user.
        let config = json!({ "default_user_id": "U123", "allowed_user_ids": ["U456"] });
        let listed = args(json!({ "user_id": "U456", "sections": [], "__config": config }));
        assert_eq!(resolve_user(&listed).unwrap(), "U456");
    }

    #[test]
    fn empty_config_still_builds_a_view() {
        let a = args(json!({ "user_id": "U1", "sections": [] }));
        assert_eq!(build_view(&a)["type"], "home");
    }

    #[test]
    fn escapes_and_renders_items() {
        let a = args(json!({
            "user_id": "U1",
            "updated_at": "2026-11-24 09:30",
            "sections": [
                { "title": "Cron", "items": ["a <b> & c"] },
                { "title": "Runs", "items": [], "empty_text": "No runs" }
            ]
        }));
        let v = build_view(&a);
        let s = v.to_string();
        assert!(s.contains("a &lt;b&gt; &amp; c"));
        assert!(s.contains("_No runs_"));
        assert!(s.contains("Last updated"));
    }

    #[test]
    fn respects_block_limit() {
        let sections: Vec<Value> = (0..60).map(|i| json!({ "title": format!("s{i}"), "items": ["x"] })).collect();
        let a = args(json!({ "user_id": "U1", "sections": sections }));
        let v = build_view(&a);
        assert!(v["blocks"].as_array().unwrap().len() <= MAX_BLOCKS);
    }

    #[test]
    fn truncates_long_text() {
        let long = "x".repeat(10_000);
        let a = args(json!({ "user_id": "U1", "sections": [{ "title": "t", "items": [long] }] }));
        let v = build_view(&a);
        let text = v["blocks"][3]["text"]["text"].as_str().unwrap();
        assert!(text.chars().count() <= MAX_SECTION_TEXT);
    }
}
