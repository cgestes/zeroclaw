pub mod view;

#[cfg(target_family = "wasm")]
mod component {
    wit_bindgen::generate!({
        path: "wit/v0",
        world: "tool-plugin",
        features: ["plugins-wit-v0"],
    });

    use crate::view::{publish_body, resolve_user, PublishArgs};
    use exports::zeroclaw::plugin::plugin_info::Guest as PluginInfo;
    use exports::zeroclaw::plugin::tool::{Guest as Tool, ToolResult};
    use zeroclaw::plugin::logging::{log_record, LogLevel, PluginAction, PluginEvent, PluginOutcome};

    const SLACK_URL: &str = "https://slack.com/api/views.publish";

    struct SlackHome;

    fn fail(msg: impl Into<String>) -> Result<ToolResult, String> {
        let msg = msg.into();
        log_record(
            LogLevel::Warn,
            &PluginEvent {
                function_name: "slack_home::tool::execute".into(),
                action: PluginAction::Send,
                outcome: Some(PluginOutcome::Failure),
                duration_ms: None,
                attrs: None,
                message: msg.clone(),
            },
        );
        Ok(ToolResult { success: false, output: String::new(), error: Some(msg) })
    }

    impl PluginInfo for SlackHome {
        fn plugin_name() -> String {
            "slack-home".into()
        }
        fn plugin_version() -> String {
            env!("CARGO_PKG_VERSION").into()
        }
    }

    impl Tool for SlackHome {
        fn name() -> String {
            "slack_home_publish".into()
        }

        fn description() -> String {
            "Publish (replace) the Slack App Home tab for one Slack user via views.publish. \
             Pass a list of sections, each with a title and a list of plain-text items \
             (e.g. scheduled cron jobs, recent cron runs, recent actions). The whole tab is \
             replaced on every call, so always send the complete content. Only the configured \
             default user and allowed_user_ids can be targeted; omit user_id to use the default."
                .into()
        }

        fn parameters_schema() -> String {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "user_id": {
                        "type": "string",
                        "description": "Slack user ID (e.g. U0123ABC) whose Home tab to publish. Optional; defaults to the operator-configured user."
                    },
                    "updated_at": {
                        "type": "string",
                        "description": "Human-readable timestamp shown as 'Last updated', e.g. '2026-11-24 09:30 CET'."
                    },
                    "sections": {
                        "type": "array",
                        "description": "Sections in display order.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": { "type": "string", "description": "Section heading (plain text)." },
                                "items": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "One line per entry. Slack mrkdwn like *bold* and `code` is allowed; <, >, & are escaped."
                                },
                                "empty_text": { "type": "string", "description": "Shown when items is empty." }
                            },
                            "required": ["title"]
                        }
                    }
                },
                "required": ["sections"]
            })
            .to_string()
        }

        fn execute(args: String) -> Result<ToolResult, String> {
            let parsed: PublishArgs = match serde_json::from_str(&args) {
                Ok(a) => a,
                Err(e) => return fail(format!("invalid arguments: {e}")),
            };
            let user = match resolve_user(&parsed) {
                Ok(u) => u,
                Err(e) => return fail(e),
            };
            let token = match zeroclaw::plugin::secrets::get("bot_token") {
                Ok(t) => t,
                Err(_) => return fail("bot_token secret is unavailable"),
            };
            let body = publish_body(&user, &parsed).to_string();

            let resp = waki::Client::new()
                .post(SLACK_URL)
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json; charset=utf-8")
                .body(body.into_bytes())
                .connect_timeout(std::time::Duration::from_secs(10))
                .send();
            let resp = match resp {
                Ok(r) => r,
                Err(e) => return fail(format!("request to slack.com failed: {e}")),
            };
            let status = resp.status_code();
            let bytes = match resp.body() {
                Ok(b) => b,
                Err(e) => return fail(format!("reading Slack response failed: {e}")),
            };
            let json: serde_json::Value = match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(_) => return fail(format!("Slack returned HTTP {status} with a non-JSON body")),
            };
            if json.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                let err = json.get("error").and_then(|v| v.as_str()).unwrap_or("unknown_error");
                let detail = json
                    .get("response_metadata")
                    .and_then(|m| m.get("messages"))
                    .map(|m| format!(" ({m})"))
                    .unwrap_or_default();
                return fail(format!("views.publish failed: {err}{detail}"));
            }

            log_record(
                LogLevel::Info,
                &PluginEvent {
                    function_name: "slack_home::tool::execute".into(),
                    action: PluginAction::Send,
                    outcome: Some(PluginOutcome::Success),
                    duration_ms: None,
                    attrs: Some(format!("{{\"sections\":{}}}", parsed.sections.len())),
                    message: "published App Home view".into(),
                },
            );
            Ok(ToolResult {
                success: true,
                output: format!("Home tab published for {user} ({} sections).", parsed.sections.len()),
                error: None,
            })
        }
    }

    export!(SlackHome);
}
