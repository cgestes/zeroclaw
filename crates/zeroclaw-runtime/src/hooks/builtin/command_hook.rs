use async_trait::async_trait;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::Duration;

use super::webhook_audit::matches_any_pattern;
use crate::hooks::traits::HookHandler;
use zeroclaw_api::hook::FileChangeEvent;
use zeroclaw_api::tool::ToolResult;
use zeroclaw_config::schema::CommandHookConfig;

/// Debounce and serialisation state for one command.
///
/// Every `HookRunner` (daemon file watchers, each agent, the channel
/// orchestrator) builds its own `CommandHook`, so this state lives in a
/// process-wide registry keyed by the command: all hooks running the same
/// command share one quiet-period timer and one run lock. The registry only
/// holds weak references; the state is dropped once no hook or pending timer
/// uses it. It holds no configuration: each hook keeps the config it was
/// built from.
struct Shared {
    /// Bumped on every matching trigger; a pending timer only fires if it is
    /// still the latest generation when its quiet period elapses.
    generation: AtomicU64,
    /// Triggers seen since the last run (exported as `ZEROCLAW_HOOK_TOOLS`).
    pending: Mutex<BTreeSet<String>>,
    /// Serialises command runs so they never overlap.
    run_lock: tokio::sync::Mutex<()>,
    /// Completed runs (for tests / diagnostics).
    runs: AtomicU64,
}

static SHARED: LazyLock<Mutex<HashMap<String, Weak<Shared>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Runs a local shell command once matching tool calls have been quiet for
/// `debounce_secs` (debounce / hysteresis). Fire-and-forget: never blocks
/// the agent loop.
pub struct CommandHook {
    config: Arc<CommandHookConfig>,
    shared: Arc<Shared>,
}

impl CommandHook {
    pub fn new(config: CommandHookConfig) -> Result<Self, String> {
        if config.command.trim().is_empty() {
            return Err("command is required when the command hook is enabled".to_string());
        }
        Ok(Self {
            shared: Shared::for_command(&config.command),
            config: Arc::new(config),
        })
    }

    #[cfg(test)]
    fn runs(&self) -> u64 {
        self.shared.runs.load(Ordering::SeqCst)
    }
}

impl Shared {
    /// The live state for `command`, created on first use.
    fn for_command(command: &str) -> Arc<Self> {
        let mut registry = lock(&SHARED);
        if let Some(shared) = registry.get(command).and_then(Weak::upgrade) {
            return shared;
        }
        registry.retain(|_, weak| weak.strong_count() > 0);
        let shared = Arc::new(Self {
            generation: AtomicU64::new(0),
            pending: Mutex::new(BTreeSet::new()),
            run_lock: tokio::sync::Mutex::new(()),
            runs: AtomicU64::new(0),
        });
        registry.insert(command.to_string(), Arc::downgrade(&shared));
        shared
    }

    fn take_pending(&self) -> String {
        let mut pending = lock(&self.pending);
        let tools = pending.iter().cloned().collect::<Vec<_>>().join(",");
        pending.clear();
        tools
    }

    /// Run `config.command` once, recording the outcome.
    async fn run(&self, config: &CommandHookConfig, tools: String) {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(&config.command)
            .env("ZEROCLAW_HOOK_TOOLS", &tools)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let timeout = Duration::from_secs(config.timeout_secs.max(1));
        let outcome = tokio::time::timeout(timeout, cmd.output()).await;
        self.runs.fetch_add(1, Ordering::SeqCst);
        let (level_ok, message, attrs) = match outcome {
            Ok(Ok(out)) => {
                let tail = |b: &[u8]| {
                    let s = String::from_utf8_lossy(b);
                    let s = s.trim();
                    let start = s.len().saturating_sub(500);
                    let mut start = start;
                    while start < s.len() && !s.is_char_boundary(start) {
                        start += 1;
                    }
                    s[start..].to_string()
                };
                (
                    out.status.success(),
                    "command hook finished",
                    ::serde_json::json!({
                        "hook": "command-hook",
                        "tools": tools,
                        "status": out.status.to_string(),
                        "stdout": tail(&out.stdout),
                        "stderr": tail(&out.stderr),
                    }),
                )
            }
            Ok(Err(e)) => (
                false,
                "command hook failed to spawn",
                ::serde_json::json!({"hook": "command-hook", "tools": tools, "error": e.to_string()}),
            ),
            Err(_) => (
                false,
                "command hook timed out and was killed",
                ::serde_json::json!({"hook": "command-hook", "tools": tools, "timeout_secs": timeout.as_secs()}),
            ),
        };
        if level_ok {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(attrs),
                message
            );
        } else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(attrs),
                message
            );
        }
    }
}

#[async_trait]
impl HookHandler for CommandHook {
    fn name(&self) -> &str {
        "command-hook"
    }

    fn priority(&self) -> i32 {
        -110
    }

    async fn on_after_tool_call(&self, tool: &str, result: &ToolResult, _duration: Duration) {
        if !result.success || !matches_any_pattern(&self.config.tool_patterns, tool) {
            return;
        }
        self.arm(tool.to_string());
    }

    async fn on_file_changed(&self, event: &FileChangeEvent) {
        if !matches_any_pattern(&self.config.file_watcher_patterns, &event.watcher) {
            return;
        }
        self.arm(format!("watch:{}", event.watcher));
    }
}

impl CommandHook {
    /// Record `trigger` and (re)arm the quiet-period timer shared by every
    /// hook running this command.
    fn arm(&self, trigger: String) {
        lock(&self.shared.pending).insert(trigger);
        let my_gen = self.shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let shared = Arc::clone(&self.shared);
        let config = Arc::clone(&self.config);
        let quiet = Duration::from_secs(config.debounce_secs);

        zeroclaw_spawn::spawn!(async move {
            tokio::time::sleep(quiet).await;
            if shared.generation.load(Ordering::SeqCst) != my_gen {
                return; // newer activity re-armed the timer
            }
            let _guard = shared.run_lock.lock().await;
            if shared.generation.load(Ordering::SeqCst) != my_gen {
                return; // activity happened while a previous run held the lock
            }
            let tools = shared.take_pending();
            shared.run(&config, tools).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok() -> ToolResult {
        ToolResult {
            success: true,
            output: "ok".into(),
            error: None,
        }
    }

    fn config(debounce_secs: u64, command: &str) -> CommandHookConfig {
        CommandHookConfig {
            enabled: true,
            command: command.to_string(),
            tool_patterns: vec!["file_*".to_string()],
            file_watcher_patterns: vec!["docs".to_string()],
            debounce_secs,
            timeout_secs: 5,
        }
    }

    fn hook(debounce_secs: u64, command: &str) -> CommandHook {
        CommandHook::new(config(debounce_secs, command)).expect("valid config")
    }

    /// Hooks share state per command, so every test needs its own command.
    fn unique_true() -> String {
        format!("true # {}", uuid::Uuid::new_v4())
    }

    /// A fresh temp file path, single-quoted for `sh`.
    fn out_file(tag: &str) -> (std::path::PathBuf, String) {
        let file =
            std::env::temp_dir().join(format!("zc-cmdhook-{tag}-{}.out", uuid::Uuid::new_v4()));
        let quoted = format!("'{}'", file.display().to_string().replace('\'', "'\\''"));
        (file, quoted)
    }

    #[test]
    fn rejects_empty_command() {
        assert!(CommandHook::new(CommandHookConfig::default()).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn burst_of_calls_runs_once_after_quiet_period() {
        let h = hook(1, &unique_true());
        for _ in 0..5 {
            h.on_after_tool_call("file_write", &ok(), Duration::ZERO)
                .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(h.runs(), 0, "must not run while activity continues");
        tokio::time::sleep(Duration::from_millis(2000)).await;
        assert_eq!(h.runs(), 1);
    }

    #[tokio::test]
    async fn non_matching_or_failed_calls_do_not_arm() {
        let h = hook(0, &unique_true());
        h.on_after_tool_call("shell", &ok(), Duration::ZERO).await;
        let failed = ToolResult {
            success: false,
            output: String::new().into(),
            error: Some("x".into()),
        };
        h.on_after_tool_call("file_write", &failed, Duration::ZERO)
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(h.runs(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exports_tool_names() {
        let (file, quoted) = out_file("tools");
        let h = hook(0, &format!("printf %s \"$ZEROCLAW_HOOK_TOOLS\" > {quoted}"));
        h.on_after_tool_call("file_write", &ok(), Duration::ZERO)
            .await;
        h.on_after_tool_call("file_edit", &ok(), Duration::ZERO)
            .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let got = std::fs::read_to_string(&file).unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        assert_eq!(got, "file_edit,file_write");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_events_arm_for_matching_watchers_only() {
        let (file, quoted) = out_file("fs");
        let h = hook(0, &format!("printf %s \"$ZEROCLAW_HOOK_TOOLS\" > {quoted}"));
        let event = |watcher: &str| FileChangeEvent {
            watcher: watcher.to_string(),
            root: "/tmp".into(),
            path: "/tmp/a.md".into(),
            rel_path: "a.md".to_string(),
            kind: zeroclaw_api::hook::FileChangeKind::Changed,
        };
        h.on_file_changed(&event("other")).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(h.runs(), 0, "non-matching watcher must not arm");
        h.on_file_changed(&event("docs")).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let got = std::fs::read_to_string(&file).unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        assert_eq!(h.runs(), 1);
        assert_eq!(got, "watch:docs");
    }

    /// Each agent, the orchestrator and the file watchers build their own
    /// `HookRunner`; they must still share one debounce timer.
    #[cfg(unix)]
    #[tokio::test]
    async fn runners_built_from_the_same_config_share_debounce() {
        let (file, quoted) = out_file("shared");
        let hooks = zeroclaw_config::schema::HooksConfig {
            enabled: true,
            builtin: zeroclaw_config::schema::BuiltinHooksConfig {
                command_hook: config(1, &format!("echo \"$ZEROCLAW_HOOK_TOOLS\" >> {quoted}")),
                ..Default::default()
            },
        };
        let a = crate::hooks::HookRunner::from_config(&hooks);
        let b = crate::hooks::HookRunner::from_config(&hooks);
        for (i, runner) in [&a, &b, &a, &b].into_iter().enumerate() {
            let tool = if i % 2 == 0 {
                "file_write"
            } else {
                "file_edit"
            };
            runner
                .fire_after_tool_call(tool, &ok(), Duration::ZERO)
                .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        tokio::time::sleep(Duration::from_millis(2000)).await;
        let got = std::fs::read_to_string(&file).unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        assert_eq!(
            got, "file_edit,file_write\n",
            "one run for calls through both runners"
        );
    }
}
