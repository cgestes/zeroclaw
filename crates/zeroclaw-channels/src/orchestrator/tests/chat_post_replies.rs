//! A reply to a message a scheduled job posted is read with that message in
//! the conversation, whoever writes it and whichever session it lands in.

use super::super::*;
use super::*;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroclaw_api::channel::ChannelConversationScope;

const PING: &str =
    "The car rental is still missing from the shared expenses. Have you chased it up yet?";

/// A daemon's channels, over one data folder and a Telegram that answers
/// `status` to every message sent.
struct Daemon {
    config: zeroclaw_config::schema::Config,
    _telegram: MockServer,
}

impl Daemon {
    async fn new(dir: &std::path::Path, status: u16) -> Self {
        let telegram = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/bot123:test-token/sendMessage"))
            .respond_with(ResponseTemplate::new(status).set_body_json(
                serde_json::json!({"ok": status == 200, "result": {"message_id": 1}}),
            ))
            .mount(&telegram)
            .await;
        let mut config = zeroclaw_config::schema::Config {
            data_dir: dir.join("data"),
            config_path: dir.join("config.toml"),
            ..Default::default()
        };
        config.channels.telegram.insert(
            "work".to_string(),
            zeroclaw_config::schema::TelegramConfig {
                enabled: true,
                bot_token: "123:test-token".to_string(),
                api_base_url: telegram.uri(),
                ..Default::default()
            },
        );
        Self {
            config,
            _telegram: telegram,
        }
    }

    /// Start over the same data folder: nothing carries on in memory.
    fn start(&self) -> (Arc<ChannelRuntimeContext>, Arc<HistoryCaptureModelProvider>) {
        let model = Arc::new(HistoryCaptureModelProvider::default());
        let ctx = test_channel_ctx_with_backend_channel_and_provider(
            zeroclaw_infra::make_session_backend(&self.config.data_dir, "sqlite").unwrap(),
            Arc::new(TelegramRecordingChannel::default()),
            model.clone(),
            1_000_000,
        );
        (ctx, model)
    }

    async fn ping(&self, target: &str, text: &str) -> anyhow::Result<()> {
        deliver_announcement(
            &self.config,
            "telegram.work",
            target,
            None,
            zeroclaw_api::channel::LinkUnfurl::default(),
            text,
        )
        .await
    }
}

fn message(sender: &str, chat: &str, topic: Option<&str>, text: &str) -> ChannelMessage {
    ChannelMessage {
        id: "m1".into(),
        sender: sender.into(),
        reply_target: topic.map_or(chat.into(), |topic| format!("{chat}:{topic}")),
        thread_ts: topic.map(Into::into),
        content: text.into(),
        channel: "telegram".into(),
        channel_alias: Some("work".into()),
        timestamp: chrono::Utc::now().timestamp() as u64,
        ..Default::default()
    }
}

/// Send `msg` through a whole turn; the conversation the model was given.
async fn turn(
    ctx: &Arc<ChannelRuntimeContext>,
    model: &HistoryCaptureModelProvider,
    msg: ChannelMessage,
) -> Vec<(String, String)> {
    process_channel_message(ctx.clone(), msg, CancellationToken::new()).await;
    let mut seen = model
        .calls
        .lock()
        .unwrap()
        .pop()
        .expect("the model was called");
    seen.retain(|(role, _)| role != "system");
    seen
}

#[tokio::test]
async fn a_reply_to_a_scheduled_message_is_read_with_it() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(tmp.path(), 200).await;
    let (ctx, model) = daemon.start();
    let say = |text| message("alice", "42", None, text);
    turn(&ctx, &model, say("What did I order?")).await;

    daemon.ping("42", PING).await.unwrap();
    let seen = turn(&ctx, &model, say("Chased it again today :)")).await;

    let roles: Vec<&str> = seen.iter().map(|(role, _)| role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant", "user"]);
    assert!(seen[0].1.ends_with("What did I order?"), "{seen:?}");
    assert!(seen[2].1.starts_with("[Posted to this chat at 20"));
    assert_eq!(seen[3].1, PING);
    assert!(seen[4].1.ends_with("Chased it again today :)"), "{seen:?}");

    // It is part of the conversation now, once, after a restart too.
    let (ctx, model) = daemon.start();
    let seen = turn(&ctx, &model, say("Thanks")).await;
    assert_eq!(seen.iter().filter(|(_, text)| text == PING).count(), 1);
}

#[tokio::test]
async fn everyone_in_a_group_can_answer_a_scheduled_message() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(tmp.path(), 200).await;
    let (ctx, model) = daemon.start();
    daemon.ping("-100:15", PING).await.unwrap();

    // Neither has a session there yet, and one answers outside the topic.
    for reply in [
        message("alice", "-100", None, "Done"),
        message("bob", "-100", Some("15"), "Done"),
    ] {
        let seen = turn(&ctx, &model, reply).await;
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert_eq!(seen[1], ("assistant".to_string(), PING.to_string()));
    }
    for elsewhere in [
        message("alice", "-100", Some("2"), "Done"),
        message("alice", "42", None, "Done"),
    ] {
        assert_eq!(turn(&ctx, &model, elsewhere).await.len(), 1);
    }
}

/// With one history for the group, a scheduled message lands once, between
/// what people said before and after it, even what the bot only overheard.
#[tokio::test]
async fn a_shared_group_reads_a_scheduled_message_in_its_place() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(tmp.path(), 200).await;
    let (ctx, model) = daemon.start();
    let say = |sender, overheard, text| ChannelMessage {
        conversation_scope: ChannelConversationScope::ReplyTarget,
        passive_context: overheard,
        ..message(sender, "-100", None, text)
    };
    let overhear = |msg| process_channel_message(ctx.clone(), msg, CancellationToken::new());

    overhear(say("alice", true, "Who paid for the car?")).await;
    daemon.ping("-100", PING).await.unwrap();
    overhear(say("bob", true, "Just chased it up")).await;
    let seen = turn(&ctx, &model, say("alice", false, "So, is it settled?")).await;

    let read = seen
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let places: Vec<usize> = [
        "[Message from alice]",
        "Who paid for the car?",
        PING,
        "[Message from bob]",
        "Just chased it up",
        "So, is it settled?",
    ]
    .iter()
    .map(|text| read.find(text).unwrap_or_else(|| panic!("{text}: {read}")))
    .collect();
    assert!(places.is_sorted(), "{read}");
    assert_eq!(read.matches(PING).count(), 1, "{read}");
}

#[tokio::test]
async fn a_busy_topic_doesnt_hide_what_the_main_room_was_sent() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(tmp.path(), 200).await;
    let (ctx, model) = daemon.start();
    daemon.ping("-100", PING).await.unwrap();
    for hour in 1..=6 {
        let text = format!("Hourly report {hour}");
        daemon.ping("-100:15", &text).await.unwrap();
    }

    let say = |text| message("alice", "-100", None, text);
    let seen = turn(&ctx, &model, say("I will")).await;
    let posts: Vec<&str> = seen
        .iter()
        .filter(|(role, _)| role == "assistant")
        .map(|(_, text)| text.as_str())
        .collect();
    let reports = [3, 4, 5, 6].map(|hour| format!("Hourly report {hour}"));
    assert_eq!(posts[0], PING);
    assert_eq!(posts[1..], reports);

    // The ones left out don't come back later, out of place.
    let seen = turn(&ctx, &model, say("Thanks")).await;
    assert!(!seen.iter().any(|(_, text)| text == "Hourly report 2"));
}

#[tokio::test]
async fn a_message_that_waited_doesnt_answer_what_came_after_it() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(tmp.path(), 200).await;
    let (ctx, model) = daemon.start();
    let mut waited = message("alice", "42", None, "Yes, do it");
    waited.timestamp -= 30;
    daemon.ping("42", PING).await.unwrap();

    assert_eq!(turn(&ctx, &model, waited).await.len(), 1);
    let seen = turn(&ctx, &model, message("alice", "42", None, "Done")).await;
    assert!(seen.iter().any(|(_, text)| text == PING), "{seen:?}");
}

#[tokio::test]
async fn a_session_never_gets_back_what_its_own_turn_sent() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(tmp.path(), 200).await;
    let (ctx, model) = daemon.start();
    let from = message("alice", "-100", None, "Tell everyone");
    zeroclaw_api::TOOL_LOOP_ACTIVE_CONVERSATION
        .scope(
            Some(zeroclaw_api::conversation_binding::ActiveConversation {
                surface: zeroclaw_api::conversation_binding::ConversationSurface::Channel,
                route: "telegram.work".into(),
                key: conversation_history_key(&from),
                agent_alias: "main".into(),
            }),
            daemon.ping("-100", PING),
        )
        .await
        .unwrap();

    let say = |sender| message(sender, "-100", None, "Done");
    assert_eq!(turn(&ctx, &model, say("alice")).await.len(), 1);
    assert_eq!(turn(&ctx, &model, say("bob")).await[1].1, PING);
}

#[tokio::test]
async fn a_message_telegram_refused_leaves_no_trace() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(tmp.path(), 400).await;
    assert!(daemon.ping("42", PING).await.is_err());
    let (ctx, model) = daemon.start();
    let seen = turn(&ctx, &model, message("alice", "42", None, "Hello")).await;
    assert_eq!(seen.len(), 1, "{seen:?}");
}
