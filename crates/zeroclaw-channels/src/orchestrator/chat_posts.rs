//! Messages an agent posts to a chat from outside that chat's own turns.
//!
//! A scheduled job's announcement reaches the chat without passing through
//! any conversation there, so whoever answers it ("done", "tomorrow") would
//! be answering something the agent has no trace of. The delivery records the
//! post, and the next message from anyone in the chat brings the posts they
//! haven't caught up on into its history, ahead of that message. It is done
//! when someone writes, not on delivery: a group has a session per person,
//! and one may not exist yet.

use super::{ChannelRuntimeContext, ChatMessage, append_bound_exchange, channel_scope};
use chrono::{DateTime, Utc};
use zeroclaw_api::channel::{ChannelConversationScope, ChannelMessage};
use zeroclaw_config::schema::Config;
use zeroclaw_infra::session_backend::{ChatPost, ChatRef};

/// How many posts a message brings in at most, the latest ones.
const MAX_POSTS: usize = 5;

/// Record that `content` was sent to a chat. The message is already out, so
/// a failure is logged, never returned.
pub(super) async fn record(
    config: &Config,
    channel: &str,
    target: &str,
    thread_id: Option<String>,
    content: String,
) {
    if !config.channels.session_persistence {
        return;
    }
    let data_dir = config.data_dir.clone();
    let backend = config.channels.session_backend.clone();
    let (post_channel, post_target, post_thread) = landing(config, channel, target, thread_id);
    // Set when a conversation's own turn sent it.
    let sent_in = zeroclaw_api::TOOL_LOOP_ACTIVE_CONVERSATION
        .try_with(|turn| turn.as_ref().map(|turn| turn.key.clone()))
        .ok()
        .flatten();
    // Opened here rather than borrowed from the running channels: a job that
    // was overdue at startup delivers before they are up.
    let recorded = tokio::task::spawn_blocking(move || {
        zeroclaw_infra::make_session_backend(&data_dir, &backend)?.record_chat_post(
            ChatRef {
                channel: &post_channel,
                target: &post_target,
                thread_id: post_thread.as_deref(),
            },
            &content,
            sent_in.as_deref(),
        )
    })
    .await
    .map_err(std::io::Error::other)
    .flatten();
    if let Err(e) = recorded {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "channel": channel,
                    "target": target,
                    "error": e.to_string(),
                })),
            "Failed to record a message posted to a chat; replies to it will lack its context"
        );
    }
}

/// Where a delivery lands, as the messages people write there name it: the
/// channel, the target and the thread of a [`ChatRef`].
fn landing(
    config: &Config,
    channel: &str,
    target: &str,
    thread_id: Option<String>,
) -> (String, String, Option<String>) {
    let mut channel = channel.to_ascii_lowercase();
    if !channel.contains('.') {
        // A bare type sends through its only instance.
        let mut of_type = config
            .channels_by_alias()
            .into_iter()
            .filter(|c| c.enabled && c.channel_type == channel);
        if let (Some(only), None) = (of_type.next(), of_type.next()) {
            channel = format!("{channel}.{}", only.alias);
        }
    }
    let target = target.to_string();
    let (target, thread_id) = match channel.split('.').next() {
        // Telegram's target names the topic, and someone's Matrix session
        // spans the room's threads.
        Some("telegram" | "matrix") => (target, None),
        // An answer is addressed to its thread.
        Some("webhook") => (thread_id.unwrap_or(target), None),
        _ => (target, thread_id),
    };
    (channel, target, thread_id)
}

/// Who catches up when `msg` is written: a chat's session, or one person's
/// where each has their own. It spans the threads of a chat that has a
/// session for each (Slack), so a new one doesn't start with old posts.
fn reader(scope: &str, msg: &ChannelMessage) -> String {
    let chat = format!("{scope} {}", msg.reply_target);
    match msg.conversation_scope {
        ChannelConversationScope::ReplyTarget => chat,
        ChannelConversationScope::Sender => format!("{chat} {}", msg.sender),
    }
}

/// Append the posts to `msg`'s chat that whoever reads it there hasn't
/// caught up on, before `msg` itself is appended. A failure leaves them for
/// the next message and never holds this one back. One history's messages
/// come here one at a time (`ConversationLaneRegistry`), so two don't both
/// bring the same posts in.
pub(super) fn catch_up(ctx: &ChannelRuntimeContext, history_key: &str, msg: &ChannelMessage) {
    if let Err(e) = append_unseen(ctx, history_key, msg) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "history_key": history_key,
                    "error": e.to_string(),
                })),
            "Failed to bring messages posted to the chat into its history"
        );
    }
}

fn append_unseen(
    ctx: &ChannelRuntimeContext,
    history_key: &str,
    msg: &ChannelMessage,
) -> anyhow::Result<()> {
    let Some(ref store) = ctx.session_store else {
        return Ok(());
    };
    let scope = channel_scope(msg);
    let chat = ChatRef {
        channel: &scope,
        target: &msg.reply_target,
        thread_id: msg.thread_ts.as_deref(),
    };
    // A ping sent to a forum topic is often answered in the group's main room.
    let topics = msg.channel == "telegram";

    let reader = reader(&scope, msg);
    let mut posts = store.unseen_chat_posts(&reader, chat, topics)?;
    // A message that waited for its turn doesn't answer what came after it,
    // and a session already knows what it sent. Times are in whole seconds.
    let received = i64::try_from(msg.timestamp)?.saturating_add(1);
    let received = DateTime::<Utc>::from_timestamp(received, 0).unwrap_or(DateTime::<Utc>::MAX_UTC);
    posts.retain(|p| p.posted_at < received && p.sent_in.as_deref() != Some(history_key));
    if posts.is_empty() {
        return Ok(());
    }
    let seen: Vec<i64> = posts.iter().map(|p| p.id).collect();
    // A busy topic doesn't crowd out what the room itself was sent.
    posts.sort_by_key(|p| (p.target != msg.reply_target, std::cmp::Reverse(p.id)));
    posts.truncate(MAX_POSTS);
    posts.sort_by_key(|p| p.id);
    let messages: Vec<ChatMessage> = posts.iter().flat_map(turns).collect();
    append_bound_exchange(ctx, history_key, &messages)?;
    store.mark_chat_posts_seen(&reader, &seen)?;
    Ok(())
}

/// A post as history holds it: a note saying where it came from, then the
/// message as the agent's own. The note is a user turn so the roles keep
/// alternating; a person's own message always starts with its timestamp or
/// their name, so it can't pass for one. Osom's app reads this wording to
/// show the post alone (`posted_note` in `osom-topics/src/chats.rs`).
fn turns(post: &ChatPost) -> [ChatMessage; 2] {
    let at = post
        .posted_at
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M:%S %Z");
    [
        ChatMessage::user(format!(
            "[Posted to this chat at {at}: you sent the next message from a scheduled job or \
             another conversation. People here have seen it, and what they write may answer it.]"
        )),
        ChatMessage::assistant(&post.content),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_post_is_kept_under_the_chat_its_answers_come_from() {
        let mut config = Config::default();
        let telegram = |enabled| zeroclaw_config::schema::TelegramConfig {
            enabled,
            ..Default::default()
        };
        config
            .channels
            .telegram
            .insert("work".into(), telegram(true));
        config
            .channels
            .telegram
            .insert("old".into(), telegram(false));
        let lands = |config: &Config, channel: &str, target: &str, thread: Option<&str>| {
            let (channel, target, thread) =
                landing(config, channel, target, thread.map(Into::into));
            format!("{channel} {target} {}", thread.unwrap_or_default())
        };
        assert_eq!(lands(&config, "telegram", "42", None), "telegram.work 42 ");
        assert_eq!(
            lands(&config, "Telegram.Work", "-100:15", Some("15")),
            "telegram.work -100:15 ",
            "Telegram ignores the thread"
        );
        assert_eq!(
            lands(&config, "webhook.hook", "alice", Some("conv-99")),
            "webhook.hook conv-99 "
        );
        assert_eq!(
            lands(&config, "slack.main", "C1", Some("17.5")),
            "slack.main C1 17.5"
        );

        config
            .channels
            .telegram
            .insert("home".into(), telegram(true));
        assert_eq!(
            lands(&config, "telegram", "42", None),
            "telegram 42 ",
            "either could have sent it"
        );
    }

    #[test]
    fn one_person_catches_up_once_across_a_chats_threads() {
        let write = |sender: &str, thread: &str, scope| {
            reader(
                "slack.main",
                &ChannelMessage {
                    sender: sender.into(),
                    reply_target: "C1".into(),
                    thread_ts: Some(thread.into()),
                    conversation_scope: scope,
                    ..Default::default()
                },
            )
        };
        let each = ChannelConversationScope::Sender;
        assert_eq!(write("alice", "17.5", each), write("alice", "18.2", each));
        assert_ne!(write("alice", "17.5", each), write("bob", "17.5", each));
        let shared = ChannelConversationScope::ReplyTarget;
        assert_eq!(write("alice", "17.5", shared), write("bob", "17.5", shared));
    }
}
