//! One-time invites to a chat channel instance.
//!
//! An operator asks the gateway for an invite to `<channel_type>.<alias>`
//! (`POST /api/channels/invites`) and sends its link to someone. On Telegram
//! the link is the bot's deep link, `https://t.me/<bot>?start=<code>`: opening
//! it sends `/start <code>`, and the channel lets that account in by its
//! numeric ID, the same write `/bind` makes, then greets them. The operator
//! never needs the person's username or ID.
//!
//! Each invite works once, until it expires, and is remembered for an hour
//! after it was used or expired, so its link can say so. Invites live in this
//! process: the gateway and the channels share it, and a channel reload keeps
//! them, but a daemon restart ends them.

// Only the Telegram channel redeems invites. Built without it, invites can
// still be made, read and cancelled, and the redeeming half goes unused.
#![cfg_attr(not(feature = "channel-telegram"), allow(dead_code))]

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use zeroclaw_config::pairing::{PairingCodePolicy, constant_time_eq};

/// The shortest life an invite may ask for.
const MIN_TTL: Duration = Duration::from_secs(60);
/// The longest life an invite may ask for.
const MAX_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How long an invite is remembered after it was used or expired.
const KEEP_OUTCOME: Duration = Duration::from_secs(60 * 60);
/// The longest greeting an invite may carry.
const MAX_WELCOME_CHARS: usize = 1000;

/// The account that used an invite.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Joined {
    /// The identity now allowed: the account's numeric ID.
    pub identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    /// The account could chat already, so nothing was written.
    pub already_allowed: bool,
}

/// Where an invite stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum InviteStatus {
    Waiting {
        channel: String,
        expires_in_secs: u64,
    },
    Joined {
        channel: String,
        #[serde(flatten)]
        joined: Joined,
    },
    Expired {
        channel: String,
    },
}

/// A new invite: `code` goes in the link, `id` reads or cancels it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Issued {
    pub id: String,
    pub code: String,
    pub channel: String,
    pub expires_in_secs: u64,
}

#[derive(Debug)]
enum Stage {
    Waiting,
    /// Held by a [`Reservation`] while the channel saves the grant.
    Redeeming,
    Joined(Joined),
}

#[derive(Debug)]
struct Invite {
    channel: String,
    code: String,
    /// When it stops working; once used, when it was used.
    expires: Instant,
    welcome: Option<String>,
    stage: Stage,
}

static INVITES: LazyLock<Mutex<HashMap<String, Invite>>> = LazyLock::new(Default::default);

/// The invites, without those used or expired over [`KEEP_OUTCOME`] ago.
fn invites() -> MutexGuard<'static, HashMap<String, Invite>> {
    let mut all = INVITES.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    all.retain(|_, invite| invite.expires + KEEP_OUTCOME > now);
    all
}

/// Whether this build redeems invites to `channel_type`: only the Telegram
/// channel does, and only when it is built in.
pub fn redeemable(channel_type: &str) -> bool {
    cfg!(feature = "channel-telegram") && channel_type == "telegram"
}

fn channel_ref(channel_type: &str, alias: &str) -> String {
    format!("{channel_type}.{alias}")
}

/// Make an invite to `<channel_type>.<alias>` that works once, for `ttl`
/// (kept between a minute and a week). `welcome` is what the channel says to
/// the person who uses it, instead of its own greeting.
pub fn issue(channel_type: &str, alias: &str, ttl: Duration, welcome: Option<String>) -> Issued {
    let ttl = ttl.clamp(MIN_TTL, MAX_TTL);
    let id = uuid::Uuid::new_v4().simple().to_string();
    // 32 alphanumerics: a valid Telegram deep-link parameter.
    let code = PairingCodePolicy::default().generate();
    let channel = channel_ref(channel_type, alias);
    let welcome = welcome
        .map(|text| {
            text.trim()
                .chars()
                .take(MAX_WELCOME_CHARS)
                .collect::<String>()
        })
        .filter(|text| !text.is_empty());
    invites().insert(
        id.clone(),
        Invite {
            channel: channel.clone(),
            code: code.clone(),
            expires: Instant::now() + ttl,
            welcome,
            stage: Stage::Waiting,
        },
    );
    Issued {
        id,
        code,
        channel,
        expires_in_secs: ttl.as_secs(),
    }
}

/// Where invite `id` stands; `None` once it is forgotten, or when this
/// process never made it (a daemon restart ends every invite).
pub fn status(id: &str) -> Option<InviteStatus> {
    let all = invites();
    let invite = all.get(id)?;
    let channel = invite.channel.clone();
    let now = Instant::now();
    Some(match &invite.stage {
        Stage::Joined(joined) => InviteStatus::Joined {
            channel,
            joined: joined.clone(),
        },
        Stage::Waiting | Stage::Redeeming if invite.expires <= now => {
            InviteStatus::Expired { channel }
        }
        Stage::Waiting | Stage::Redeeming => InviteStatus::Waiting {
            channel,
            expires_in_secs: invite.expires.saturating_duration_since(now).as_secs(),
        },
    })
}

/// The channel (`<type>.<alias>`) invite `id` is to, while it is remembered.
pub fn channel_of(id: &str) -> Option<String> {
    invites().get(id).map(|invite| invite.channel.clone())
}

/// Stop invite `id` from working. False when there was no such invite.
pub fn cancel(id: &str) -> bool {
    invites().remove(id).is_some()
}

/// What an invite code is to the channel that receives it.
#[derive(Debug)]
pub(crate) enum Redemption {
    /// A waiting invite, now held for the caller.
    Ready(Reservation),
    /// One of this channel's invites, used or expired.
    Gone,
    /// No invite this channel knows.
    Unknown,
}

/// Look up the invite `code` to `<channel_type>.<alias>`, and hold it while
/// the channel saves the grant when it waits, so nobody else can use it
/// meanwhile.
pub(crate) fn reserve(channel_type: &str, alias: &str, code: &str) -> Redemption {
    let channel = channel_ref(channel_type, alias);
    let mut all = invites();
    let Some((id, invite)) = all
        .iter_mut()
        .find(|(_, invite)| invite.channel == channel && constant_time_eq(&invite.code, code))
    else {
        return Redemption::Unknown;
    };
    if invite.expires <= Instant::now() || !matches!(invite.stage, Stage::Waiting) {
        return Redemption::Gone;
    }
    invite.stage = Stage::Redeeming;
    Redemption::Ready(Reservation {
        id: id.clone(),
        welcome: invite.welcome.clone(),
    })
}

/// An invite held by [`reserve`]. [`Reservation::commit`] spends it; dropping
/// it uncommitted hands it back, so a grant that could not be saved leaves
/// the link working.
#[derive(Debug)]
pub(crate) struct Reservation {
    id: String,
    /// What the invite asked the channel to say.
    pub(crate) welcome: Option<String>,
}

impl Reservation {
    /// The invite was used by `joined`.
    pub(crate) fn commit(self, joined: Joined) {
        if let Some(invite) = invites().get_mut(&self.id) {
            invite.expires = Instant::now();
            invite.stage = Stage::Joined(joined);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(invite) = invites().get_mut(&self.id)
            && matches!(invite.stage, Stage::Redeeming)
        {
            invite.stage = Stage::Waiting;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(identity: &str) -> Joined {
        Joined {
            identity: identity.into(),
            ..Joined::default()
        }
    }

    fn ready(redemption: Redemption) -> Reservation {
        match redemption {
            Redemption::Ready(held) => held,
            other => panic!("expected a waiting invite, got {other:?}"),
        }
    }

    #[test]
    fn only_telegram_redeems_and_only_when_built_in() {
        assert_eq!(redeemable("telegram"), cfg!(feature = "channel-telegram"));
        assert!(!redeemable("slack"));
    }

    #[test]
    fn an_invite_works_once_and_says_who_used_it() {
        let issued = issue("telegram", "invite_once", Duration::from_secs(600), None);
        assert_eq!(issued.channel, "telegram.invite_once");
        assert_eq!(issued.code.len(), 32);
        assert!(issued.code.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert!(matches!(
            status(&issued.id),
            Some(InviteStatus::Waiting { expires_in_secs, .. }) if expires_in_secs > 590
        ));

        let held = ready(reserve("telegram", "invite_once", &issued.code));
        assert!(
            matches!(
                reserve("telegram", "invite_once", &issued.code),
                Redemption::Gone
            ),
            "nobody else can use an invite being redeemed"
        );
        held.commit(joined("4242"));
        assert_eq!(
            status(&issued.id),
            Some(InviteStatus::Joined {
                channel: "telegram.invite_once".into(),
                joined: joined("4242"),
            })
        );
        assert!(
            matches!(
                reserve("telegram", "invite_once", &issued.code),
                Redemption::Gone
            ),
            "a used invite is spent"
        );
    }

    #[test]
    fn a_grant_that_was_not_saved_hands_the_invite_back() {
        let issued = issue("telegram", "invite_back", Duration::from_secs(600), None);
        drop(ready(reserve("telegram", "invite_back", &issued.code)));
        assert!(matches!(
            status(&issued.id),
            Some(InviteStatus::Waiting { .. })
        ));
        ready(reserve("telegram", "invite_back", &issued.code));
    }

    #[test]
    fn an_invite_is_for_its_own_channel_only() {
        let issued = issue("telegram", "invite_mine", Duration::from_secs(600), None);
        assert!(matches!(
            reserve("telegram", "invite_other", &issued.code),
            Redemption::Unknown
        ));
        assert!(matches!(
            reserve("telegram", "invite_mine", "not-the-code"),
            Redemption::Unknown
        ));
        assert_eq!(
            channel_of(&issued.id).as_deref(),
            Some("telegram.invite_mine")
        );
    }

    #[test]
    fn a_cancelled_invite_is_gone() {
        let issued = issue("telegram", "invite_cancel", Duration::from_secs(600), None);
        assert!(cancel(&issued.id));
        assert!(!cancel(&issued.id));
        assert_eq!(status(&issued.id), None);
        assert!(matches!(
            reserve("telegram", "invite_cancel", &issued.code),
            Redemption::Unknown
        ));
    }

    #[test]
    fn an_expired_invite_cannot_be_used() {
        let issued = issue("telegram", "invite_expired", Duration::from_secs(600), None);
        invites().get_mut(&issued.id).unwrap().expires = Instant::now();
        assert_eq!(
            status(&issued.id),
            Some(InviteStatus::Expired {
                channel: "telegram.invite_expired".into()
            })
        );
        assert!(matches!(
            reserve("telegram", "invite_expired", &issued.code),
            Redemption::Gone
        ));
    }

    #[test]
    fn lifetimes_and_greetings_are_kept_within_bounds() {
        let short = issue(
            "telegram",
            "invite_bounds",
            Duration::ZERO,
            Some("  ".into()),
        );
        assert_eq!(short.expires_in_secs, MIN_TTL.as_secs());
        let long = issue(
            "telegram",
            "invite_bounds",
            Duration::from_secs(u64::MAX / 4),
            Some("x".repeat(MAX_WELCOME_CHARS + 10)),
        );
        assert_eq!(long.expires_in_secs, MAX_TTL.as_secs());
        assert_eq!(
            ready(reserve("telegram", "invite_bounds", &short.code))
                .welcome
                .clone(),
            None,
            "a blank greeting is none"
        );
        assert_eq!(
            ready(reserve("telegram", "invite_bounds", &long.code))
                .welcome
                .as_ref()
                .map(|w| w.chars().count()),
            Some(MAX_WELCOME_CHARS)
        );
    }
}
