//! Spaces in the daemon: the committer (`[spaces_sync]`), the one thing that
//! commits and pushes the git repository holding the `[spaces.<id>]`
//! folders, and the `space_commit` frames that announce commits on the
//! daemon event bus.
//!
//! Every tick it commits edits inside a space once they have been quiet for
//! `space_quiet_secs` (so clients see them within seconds), the rest of the
//! repository after `quiet_secs`, and with a `remote`, runs a fetch / merge /
//! push round every `remote_interval_secs`, backing off on failure. An
//! `agent_end` frame commits that agent's spaces at once. Spaces and settings
//! are read from the live config on every tick, so changes apply without a
//! reload. All git work goes through `zeroclaw-spaces`, under its lock.
//!
//! Uncommitted edits inside a space are authored by the agent that owns it;
//! edits elsewhere in the repository by `external`. Client edits arrive
//! through `/api/spaces` and carry the client's own author.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use zeroclaw_config::live::LiveConfigHandle;
use zeroclaw_config::schema::{Config, SpacesSyncConfig};
use zeroclaw_spaces::{Author, EventSink, Repo, Space};

const TICK: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(3600);

/// `type` of the daemon event-bus frame that announces a space commit.
pub const COMMIT_FRAME_TYPE: &str = "space_commit";

/// A declared, enabled space, resolved from the config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfiguredSpace {
    pub id: String,
    pub dir: PathBuf,
    /// Alias of the agent whose workspace holds the space.
    pub agent: String,
}

impl ConfiguredSpace {
    /// Space `id` of `config`, if it is declared, enabled and valid.
    pub fn resolve(config: &Config, id: &str) -> Option<Self> {
        let dir = config.space_dir(id)?;
        let agent = config.spaces.get(id)?.agent.clone();
        Some(Self {
            id: id.to_string(),
            dir,
            agent,
        })
    }

    /// Every declared, enabled and valid space of `config`.
    pub fn all(config: &Config) -> Vec<Self> {
        config
            .spaces
            .keys()
            .filter_map(|id| Self::resolve(config, id))
            .collect()
    }

    /// Open the space. Blocking: runs `git`. Its uncommitted edits are
    /// authored by its agent and its commits announced on `events`.
    pub fn open(&self, events: &broadcast::Sender<Value>) -> zeroclaw_spaces::Result<Space> {
        Ok(Space::open(&self.dir)?
            .owned_by(Author::agent(&self.agent))
            .with_events(event_sink(events.clone())))
    }
}

/// Announce each commit as a [`COMMIT_FRAME_TYPE`] frame on the daemon
/// event bus.
pub fn event_sink(events: broadcast::Sender<Value>) -> EventSink {
    EventSink::new(move |e| {
        // No subscribers is fine.
        let _ = events.send(json!({
            "type": COMMIT_FRAME_TYPE,
            "repo": e.repo,
            "head": e.head,
            "paths": e.paths,
            "author": e.author,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        }));
    })
}

/// The commit a [`COMMIT_FRAME_TYPE`] frame announces.
pub fn commit_from_frame(frame: &Value) -> Option<zeroclaw_spaces::Event> {
    if frame.get("type")?.as_str()? != COMMIT_FRAME_TYPE {
        return None;
    }
    serde_json::from_value(frame.clone()).ok()
}

/// What the committer keeps between ticks.
#[derive(Default)]
struct State {
    space_pending: BTreeMap<String, Option<SystemTime>>,
    repo_pending: BTreeMap<PathBuf, Option<SystemTime>>,
    next_remote: Option<Instant>,
    remote_backoff: Duration,
}

/// The spaces and settings one round works on, read from the live config.
struct Round {
    sync: SpacesSyncConfig,
    spaces: Vec<ConfiguredSpace>,
}

impl Round {
    /// `None` when the committer is disabled or no space is declared.
    fn read(live: &LiveConfigHandle) -> Option<Self> {
        let config = live.read();
        if !config.spaces_sync.enabled {
            return None;
        }
        let spaces = ConfiguredSpace::all(&config);
        (!spaces.is_empty()).then(|| Self {
            sync: config.spaces_sync.clone(),
            spaces,
        })
    }
}

/// Start the committer. It reads `[spaces_sync]` and `[spaces.<id>]` from
/// `live` on every tick and idles while it is disabled or no space is
/// declared. It listens on `events` for `agent_end` frames and announces its
/// commits there.
pub fn spawn(
    live: LiveConfigHandle,
    events: broadcast::Sender<Value>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let rx = events.subscribe();
    zeroclaw_spawn::spawn!(run(live, events, rx, cancel))
}

/// The `agent_alias` of an `agent_end` frame, which `AgentTurnGuard`
/// emits through the broadcast observer when a turn finishes.
fn agent_end_alias(frame: &Value) -> Option<&str> {
    if frame.get("type").and_then(Value::as_str) != Some("agent_end") {
        return None;
    }
    frame
        .get("agent_alias")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

async fn run_blocking(
    mut state: State,
    f: impl FnOnce(&mut State) + Send + 'static,
) -> Option<State> {
    match tokio::task::spawn_blocking(move || {
        f(&mut state);
        state
    })
    .await
    {
        Ok(s) => Some(s),
        Err(e) => {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(json!({"error": e.to_string()})),
                "spaces committer stopped"
            );
            None
        }
    }
}

async fn run(
    live: LiveConfigHandle,
    events: broadcast::Sender<Value>,
    mut rx: broadcast::Receiver<Value>,
    cancel: CancellationToken,
) {
    let mut state = State::default();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            _ = tick.tick() => {
                let Some(work) = Round::read(&live) else {
                    state = State::default();
                    continue;
                };
                let events = events.clone();
                let Some(next) = run_blocking(state, move |s| round(s, &work, &events)).await else {
                    return;
                };
                state = next;
            }
            frame = rx.recv() => match frame {
                Ok(frame) => {
                    let Some(alias) = agent_end_alias(&frame) else {
                        continue;
                    };
                    let Some(work) = Round::read(&live) else {
                        continue;
                    };
                    let owned: Vec<ConfiguredSpace> =
                        work.spaces.into_iter().filter(|s| s.agent == alias).collect();
                    if owned.is_empty() {
                        continue;
                    }
                    let events = events.clone();
                    let Some(next) =
                        run_blocking(state, move |s| commit_spaces(s, &owned, &events)).await
                    else {
                        return;
                    };
                    state = next;
                }
                // Missed frames only delay a commit until the next quiet round.
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
        }
    }
    // Leave nothing uncommitted on an orderly stop.
    if let Some(work) = Round::read(&live) {
        let _ = tokio::task::spawn_blocking(move || final_commit(&work, &events)).await;
    }
}

/// Commit the pending edits of `spaces` now (an agent's turn just ended).
fn commit_spaces(state: &mut State, spaces: &[ConfiguredSpace], events: &broadcast::Sender<Value>) {
    for configured in spaces {
        let result = configured
            .open(events)
            .and_then(|space| space.snapshot(None));
        match result {
            Ok(_) => {
                state.space_pending.insert(configured.id.clone(), None);
            }
            Err(e) => warn(
                "spaces: post-turn commit failed",
                json!({"space": configured.id, "error": e.to_string()}),
            ),
        }
    }
}

fn warn(msg: &str, attrs: Value) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(attrs),
        msg
    );
}

fn note(msg: &str, attrs: Value) {
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(attrs),
        msg
    );
}

/// Add `space`'s repository to `repos`, with `agent` as the owner of the
/// space's folder, so repository-wide commits author space edits correctly.
fn add_repo(repos: &mut BTreeMap<PathBuf, Repo>, space: &Space, agent: &str) {
    match repos.entry(space.repo().top().to_path_buf()) {
        // The space's own repository already knows its owner.
        std::collections::btree_map::Entry::Vacant(slot) => {
            slot.insert(space.repo().clone());
        }
        std::collections::btree_map::Entry::Occupied(mut slot) => {
            slot.get_mut()
                .add_owner(space.prefix(), Author::agent(agent));
        }
    }
}

/// The wait before the next remote round after one failed.
fn next_backoff(current: Duration, interval: Duration) -> Duration {
    (current * 2).max(interval).min(MAX_BACKOFF.max(interval))
}

fn round(state: &mut State, work: &Round, events: &broadcast::Sender<Value>) {
    let sync = &work.sync;
    let max_wait = Duration::from_secs(sync.max_wait_secs);
    let declared: BTreeSet<&str> = work.spaces.iter().map(|s| s.id.as_str()).collect();
    state
        .space_pending
        .retain(|id, _| declared.contains(id.as_str()));

    let mut repos: BTreeMap<PathBuf, Repo> = BTreeMap::new();
    for configured in &work.spaces {
        let space = match configured.open(events) {
            Ok(s) => s,
            Err(e) => {
                warn(
                    "spaces: cannot open space",
                    json!({"space": configured.id, "error": e.to_string()}),
                );
                continue;
            }
        };
        let pending = state
            .space_pending
            .entry(configured.id.clone())
            .or_default();
        if let Err(e) = space.commit_quiet(
            Duration::from_secs(sync.space_quiet_secs),
            pending,
            max_wait,
        ) {
            warn(
                "spaces: commit failed",
                json!({"space": configured.id, "error": e.to_string()}),
            );
        }
        add_repo(&mut repos, &space, &configured.agent);
    }
    state.repo_pending.retain(|top, _| repos.contains_key(top));

    let pathspec = zeroclaw_spaces::repo_pathspec(&sync.exclude);
    for (top, repo) in &repos {
        let pending = state.repo_pending.entry(top.clone()).or_default();
        if let Err(e) = repo.commit_quiet(
            &pathspec,
            Duration::from_secs(sync.quiet_secs),
            pending,
            max_wait,
        ) {
            warn(
                "spaces: commit failed",
                json!({"repo": top, "error": e.to_string()}),
            );
        }
    }

    if sync.remote.is_empty() || state.next_remote.is_some_and(|at| Instant::now() < at) {
        return;
    }
    let interval = Duration::from_secs(sync.remote_interval_secs.max(10));
    let mut failed = false;
    for (top, repo) in &repos {
        match repo.sync_remote(
            &sync.remote,
            &sync.branch,
            &sync.exclude,
            Duration::from_secs(sync.timeout_secs.max(5)),
        ) {
            Ok(out) if out.merged || out.pushed => note(
                "spaces: synced with the remote",
                json!({"repo": top, "merged": out.merged, "pushed": out.pushed,
                       "conflicts": out.conflicts.len()}),
            ),
            Ok(_) => {}
            Err(e) => {
                failed = true;
                warn(
                    "spaces: remote round failed",
                    json!({"repo": top, "error": e.to_string()}),
                );
            }
        }
    }
    state.remote_backoff = if failed {
        next_backoff(state.remote_backoff, interval)
    } else {
        Duration::ZERO
    };
    state.next_remote = Some(Instant::now() + interval.max(state.remote_backoff));
}

fn final_commit(work: &Round, events: &broadcast::Sender<Value>) {
    let mut repos: BTreeMap<PathBuf, Repo> = BTreeMap::new();
    for configured in &work.spaces {
        if let Ok(space) = configured.open(events) {
            add_repo(&mut repos, &space, &configured.agent);
        }
    }
    let pathspec = zeroclaw_spaces::repo_pathspec(&work.sync.exclude);
    for (top, repo) in repos {
        if let Err(e) = repo.snapshot(&pathspec, None) {
            warn(
                "spaces: final commit failed",
                json!({"repo": top, "error": e.to_string()}),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_config::live::LiveConfig;
    use zeroclaw_config::schema::{AliasedAgentConfig, SpaceConfig};

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo_with_readme(dir: &std::path::Path) {
        std::fs::create_dir_all(dir).expect("mkdir");
        std::fs::write(dir.join("README.md"), "# Init\n").expect("write");
        git(dir, &["init", "-q"]);
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-qm", "init"]);
    }

    /// A config whose agent `alias` has its workspace at `workspace` and owns
    /// space `id` at `path` inside it.
    fn add_space(
        config: &mut Config,
        id: &str,
        alias: &str,
        workspace: &std::path::Path,
        path: &str,
    ) {
        let mut agent = AliasedAgentConfig::default();
        agent.workspace.path = Some(workspace.to_path_buf());
        config.agents.insert(alias.into(), agent);
        config.spaces.insert(
            id.into(),
            SpaceConfig {
                enabled: true,
                agent: alias.into(),
                review_agent: String::new(),
                path: path.into(),
                title: String::new(),
            },
        );
    }

    #[test]
    fn a_round_commits_quiet_space_edits_as_the_owner_and_leaves_fresh_ones() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("procedures")).expect("mkdir");
        std::fs::write(ws.join("procedures/a.md"), "a\n").expect("write");
        git(&ws, &["init", "-q"]);
        git(&ws, &["add", "-A"]);
        git(&ws, &["commit", "-qm", "init"]);
        let mut config = Config::default();
        add_space(&mut config, "home", "luc", &ws, "procedures");
        let work = Round {
            sync: SpacesSyncConfig {
                enabled: true,
                space_quiet_secs: 0,
                quiet_secs: 3600,
                ..SpacesSyncConfig::default()
            },
            spaces: ConfiguredSpace::all(&config),
        };
        let (events, _) = broadcast::channel(16);
        let mut state = State::default();
        std::fs::write(ws.join("procedures/a.md"), "a\nb\n").expect("write");
        std::fs::write(ws.join("notes.md"), "outside\n").expect("write");
        round(&mut state, &work, &events);
        let status = git(&ws, &["status", "--porcelain"]);
        assert_eq!(
            status, "?? notes.md",
            "the space edit is committed, the fresh outside edit waits"
        );
        assert_eq!(git(&ws, &["log", "-1", "--format=%an"]), "luc");
        final_commit(&work, &events);
        assert_eq!(
            git(&ws, &["status", "--porcelain"]),
            "",
            "an orderly stop commits the rest"
        );
        assert_eq!(
            git(&ws, &["log", "-1", "--format=%an"]),
            "external",
            "the edit outside every space is external"
        );
    }

    #[test]
    fn commits_are_announced_as_frames_on_the_bus() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws");
        repo_with_readme(&ws);
        let mut config = Config::default();
        add_space(&mut config, "home", "luc", &ws, ".");
        let (events, mut rx) = broadcast::channel(16);
        std::fs::write(ws.join("README.md"), "# Changed\n").expect("write");
        let space = ConfiguredSpace::resolve(&config, "home")
            .expect("declared")
            .open(&events)
            .expect("opens");
        space.snapshot(None).expect("snapshot");
        let frame = rx.try_recv().expect("a frame");
        assert_eq!(frame["type"], COMMIT_FRAME_TYPE);
        let event = commit_from_frame(&frame).expect("a commit frame");
        assert_eq!(event.head, git(&ws, &["rev-parse", "HEAD"]));
        assert_eq!(event.paths, vec!["README.md".to_string()]);
        assert_eq!(event.author, "luc");
        assert!(commit_from_frame(&json!({"type": "agent_end"})).is_none());
    }

    #[tokio::test]
    async fn agent_end_commits_only_the_agents_spaces_from_the_live_config() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let personal = tmp.path().join("personal");
        let family = tmp.path().join("family");
        repo_with_readme(&personal);
        repo_with_readme(&family);
        std::fs::write(personal.join("README.md"), "# Personal updated\n").expect("write");
        std::fs::write(family.join("README.md"), "# Family dirty\n").expect("write");

        // Start with no spaces; declare them afterwards through the live
        // config, as the dashboard would.
        let live = LiveConfig::new(Config::default());
        let (events, _) = broadcast::channel(16);
        let cancel = CancellationToken::new();
        let handle = spawn(live.handle(), events.clone(), cancel.clone());

        let mut config = Config {
            spaces_sync: SpacesSyncConfig {
                enabled: true,
                space_quiet_secs: 3600,
                quiet_secs: 3600,
                ..SpacesSyncConfig::default()
            },
            ..Config::default()
        };
        add_space(&mut config, "personal", "luc", &personal, ".");
        add_space(&mut config, "family", "family", &family, ".");
        let revision = live.next_revision().expect("revision");
        live.publish(revision, config).expect("publish");

        let mut frames = events.subscribe();
        events
            .send(json!({
                "type": "agent_end",
                "source": "observability",
                "agent_alias": "luc",
                "channel": "telegram",
                "turn_id": "turn-1"
            }))
            .expect("send");

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !git(&personal, &["status", "--porcelain"]).is_empty() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            git(&personal, &["status", "--porcelain"]),
            "",
            "luc's space committed on agent_end"
        );
        assert_eq!(git(&personal, &["log", "-1", "--format=%an"]), "luc");
        assert!(
            !git(&family, &["status", "--porcelain"]).is_empty(),
            "family's space is left alone"
        );
        let announced = std::iter::from_fn(|| frames.try_recv().ok())
            .filter_map(|f| commit_from_frame(&f))
            .any(|e| e.paths == vec!["README.md".to_string()] && e.author == "luc");
        assert!(announced, "the commit is announced on the bus");

        cancel.cancel();
        handle.await.expect("committer stops");
    }

    #[test]
    fn space_dir_rejects_paths_that_escape_the_workspace() {
        let mut cfg = Config::default();
        let ws = std::path::Path::new("/srv/agents/luc/workspace");
        add_space(&mut cfg, "personal", "luc", ws, ".");
        add_space(&mut cfg, "escape", "luc", ws, "../family");
        add_space(&mut cfg, "abs", "luc", ws, "/etc");
        assert!(cfg.space_dir("personal").is_some());
        assert!(
            cfg.space_dir("escape").is_none(),
            "parent traversal must be rejected"
        );
        assert!(
            cfg.space_dir("abs").is_none(),
            "absolute space path must be rejected"
        );
    }

    #[test]
    fn remote_backoff_doubles_up_to_the_cap_and_never_panics() {
        let minute = Duration::from_secs(60);
        assert_eq!(next_backoff(Duration::ZERO, minute), minute);
        assert_eq!(next_backoff(minute, minute), 2 * minute);
        assert_eq!(next_backoff(MAX_BACKOFF, minute), MAX_BACKOFF);
        let long = Duration::from_secs(7200);
        assert_eq!(
            next_backoff(MAX_BACKOFF, long),
            long,
            "an interval above the cap wins"
        );
    }
}
