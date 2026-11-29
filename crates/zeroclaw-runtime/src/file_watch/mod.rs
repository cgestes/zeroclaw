//! File watchers (`[file_watchers.<name>]`): daemon-level directory watching.
//!
//! Each watcher observes a directory tree, debounces raw notify events, and
//! for every changed file (deduplicated by content hash):
//! 1. fires the `on_file_changed` lifecycle hook (reusable by any hook,
//!    e.g. `hooks.builtin.command_hook.file_watcher_patterns`), then
//! 2. runs the watcher's built-in actions (canvas mirror today).
//!
//! An optional initial pass (`sync_on_start`) replays every existing file
//! through the actions — not the hooks — so in-memory targets such as the
//! canvas are rebuilt after a daemon restart.

pub mod canvas;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use glob::{MatchOptions, Pattern};
use notify::{EventKind, RecursiveMode, Watcher as _};
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::hook::{FileChangeEvent, FileChangeKind};
use zeroclaw_config::schema::{FileWatcherCanvasConfig, FileWatcherConfig};

use crate::hooks::HookRunner;
use crate::tools::CanvasStore;

const GLOB_OPTS: MatchOptions = MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

/// Files larger than this are never read: the canvas cannot hold them, and
/// change detection falls back to their size and modification time.
const MAX_READ_BYTES: u64 = crate::tools::MAX_CONTENT_SIZE as u64;

/// A debounced batch is flushed after at most this many debounce periods,
/// even if changes keep arriving.
const MAX_DEBOUNCE_PERIODS: u32 = 10;

fn log_info(watcher: &str, msg: &str, attrs: serde_json::Value) {
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_attrs(serde_json::json!({"watcher": watcher, "detail": attrs})),
        msg
    );
}

fn log_warn(watcher: &str, msg: &str, attrs: serde_json::Value) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(serde_json::json!({"watcher": watcher, "detail": attrs})),
        msg
    );
}

fn content_hash(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// Change fingerprint of a file too large to read: size and mtime.
fn metadata_hash(meta: &std::fs::Metadata) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (meta.len(), meta.modified().ok()).hash(&mut h);
    h.finish()
}

/// `rel_path` is `/`-separated. Hidden components (`.git`, editor swap
/// files) are never watched.
fn is_hidden(rel_path: &str) -> bool {
    rel_path.split('/').any(|c| c.starts_with('.'))
}

fn now_local() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M").to_string()
}

/// Compiled include/exclude filter relative to the watched root.
struct PathFilter {
    include: Vec<Pattern>,
    exclude: Vec<Pattern>,
}

impl PathFilter {
    fn new(include: &[String], exclude: &[String]) -> Result<Self> {
        let compile = |pats: &[String]| -> Result<Vec<Pattern>> {
            pats.iter()
                .map(|p| Pattern::new(p).with_context(|| format!("invalid glob '{p}'")))
                .collect()
        };
        Ok(Self {
            include: compile(include)?,
            exclude: compile(exclude)?,
        })
    }

    /// `rel_path` is `/`-separated. Hidden components are always excluded.
    fn admits(&self, rel_path: &str) -> bool {
        if rel_path.is_empty() || is_hidden(rel_path) {
            return false;
        }
        let included = self.include.is_empty()
            || self
                .include
                .iter()
                .any(|p| p.matches_with(rel_path, GLOB_OPTS));
        included
            && !self
                .exclude
                .iter()
                .any(|p| p.matches_with(rel_path, GLOB_OPTS))
    }
}

/// Canvas mirror state for one watcher.
struct CanvasMirror {
    cfg: FileWatcherCanvasConfig,
    store: CanvasStore,
    /// rel_path → (canvas id, title) of documents currently mirrored.
    docs: BTreeMap<String, (String, String)>,
    /// Last rendered index body (without timestamp) to avoid no-op frames.
    last_index_body: Option<String>,
}

impl CanvasMirror {
    fn push(&self, watcher: &str, id: &str, content: &str) {
        if content.len() > crate::tools::MAX_CONTENT_SIZE {
            log_warn(
                watcher,
                "file watcher: document too large for the canvas; skipped",
                serde_json::json!({"canvas_id": id, "bytes": content.len()}),
            );
            return;
        }
        if self
            .store
            .render(id, &self.cfg.content_type, content)
            .is_none()
        {
            log_warn(
                watcher,
                "file watcher: canvas limit reached; document not mirrored",
                serde_json::json!({"canvas_id": id}),
            );
        }
    }

    /// Canvas id for `rel_path`: the id it is already mirrored under, else its
    /// conventional id, suffixed when the index or another mirrored document
    /// already uses it (`a/b.md` and `a-b.md` both map to `a-b`).
    fn assign_id(&self, watcher: &str, rel_path: &str) -> String {
        if let Some((id, _)) = self.docs.get(rel_path) {
            return id.clone();
        }
        let index_id = self.cfg.index_canvas_id.as_str();
        let wanted = canvas::canvas_id(rel_path, index_id);
        let id = canvas::disambiguate(&wanted, |id| {
            (!index_id.is_empty() && id == index_id)
                || self.docs.values().any(|(other, _)| other == id)
        });
        if id != wanted {
            log_warn(
                watcher,
                "file watcher: canvas id already in use; document mirrored under a suffixed id",
                serde_json::json!({"rel_path": rel_path, "wanted": wanted, "canvas_id": id}),
            );
        }
        id
    }

    fn apply(&mut self, watcher: &str, root_name: &str, rel_path: &str, content: Option<&str>) {
        match content {
            Some(text) if !(self.cfg.skip_stubs && canvas::is_stub(text)) => {
                let id = self.assign_id(watcher, rel_path);
                let rendered = canvas::render_document(
                    text,
                    rel_path,
                    &self.cfg.link_base_url,
                    &self.cfg.header_template,
                    root_name,
                    &now_local(),
                );
                self.push(watcher, &id, &rendered);
                self.docs
                    .insert(rel_path.to_string(), (id, canvas::title(text, rel_path)));
            }
            // Removed, too large, or became a stub: clear it if we had
            // mirrored it.
            _ => {
                if let Some((id, _)) = self.docs.remove(rel_path) {
                    self.store.clear(&id);
                }
            }
        }
    }

    fn refresh_index(&mut self, watcher: &str, root_name: &str) {
        if self.cfg.index_canvas_id.is_empty() {
            return;
        }
        let entries: Vec<canvas::IndexEntry<'_>> = self
            .docs
            .iter()
            .map(|(rel, (id, title))| canvas::IndexEntry {
                rel_path: rel,
                title,
                canvas_id: id,
            })
            .collect();
        let body = canvas::render_index_body(root_name, &self.cfg.link_base_url, &entries);
        if self.last_index_body.as_deref() == Some(body.as_str()) {
            return;
        }
        let doc = canvas::render_index(
            root_name,
            &self.cfg.link_base_url,
            &now_local(),
            &body,
            entries.len(),
        );
        let id = self.cfg.index_canvas_id.clone();
        self.push(watcher, &id, &doc);
        self.last_index_body = Some(body);
    }
}

/// One configured watcher and its per-file state.
pub struct FileWatcher {
    name: String,
    root: PathBuf,
    root_name: String,
    filter: PathFilter,
    debounce: Duration,
    sync_on_start: bool,
    /// rel_path → content hash of files last seen (dedups no-op writes).
    hashes: HashMap<String, u64>,
    mirror: Option<CanvasMirror>,
    hooks: Option<Arc<HookRunner>>,
}

impl FileWatcher {
    pub fn new(
        name: &str,
        cfg: &FileWatcherConfig,
        canvas_store: Option<CanvasStore>,
        hooks: Option<Arc<HookRunner>>,
    ) -> Result<Self> {
        if cfg.path.trim().is_empty() {
            anyhow::bail!("file_watchers.{name}.path is required");
        }
        let root = PathBuf::from(shellexpand::tilde(cfg.path.trim()).into_owned());
        if !root.is_absolute() {
            anyhow::bail!("file_watchers.{name}.path must be absolute");
        }
        let root = root
            .canonicalize()
            .with_context(|| format!("file_watchers.{name}.path {}", root.display()))?;
        if !root.is_dir() {
            anyhow::bail!("file_watchers.{name}.path is not a directory");
        }
        let mirror = match (cfg.canvas.enabled, canvas_store) {
            (false, _) => None,
            (true, None) => {
                log_warn(
                    name,
                    "file watcher: canvas mirror enabled but no canvas store (gateway off?)",
                    serde_json::json!({}),
                );
                None
            }
            (true, Some(store)) => {
                if !crate::tools::ALLOWED_CONTENT_TYPES.contains(&cfg.canvas.content_type.as_str())
                {
                    anyhow::bail!(
                        "file_watchers.{name}.canvas.content_type '{}' is not one of {:?}",
                        cfg.canvas.content_type,
                        crate::tools::ALLOWED_CONTENT_TYPES
                    );
                }
                Some(CanvasMirror {
                    cfg: cfg.canvas.clone(),
                    store,
                    docs: BTreeMap::new(),
                    last_index_body: None,
                })
            }
        };
        let root_name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(Self {
            name: name.to_string(),
            filter: PathFilter::new(&cfg.include, &cfg.exclude)?,
            debounce: Duration::from_millis(cfg.debounce_ms.max(50)),
            sync_on_start: cfg.sync_on_start,
            hashes: HashMap::new(),
            mirror,
            hooks,
            root,
            root_name,
        })
    }

    /// `path` relative to the (canonical) root, `/`-separated (`""` for the
    /// root itself); `None` when it lies outside the root. Event paths can
    /// arrive non-canonical (`/var` vs `/private/var` on macOS, `\\?\` on
    /// Windows), so when the plain prefix strip fails the nearest existing
    /// ancestor is canonicalised. The last component is never resolved: a
    /// symlink stays a symlink and is rejected later by [`Self::lstat`].
    fn relative(&self, path: &Path) -> Option<String> {
        let canonical;
        let rel = match path.strip_prefix(&self.root) {
            Ok(rel) => rel,
            Err(_) => {
                canonical = Self::canonicalize_ancestor(path)?;
                canonical.strip_prefix(&self.root).ok()?
            }
        };
        let mut parts = Vec::new();
        for component in rel.components() {
            let Component::Normal(part) = component else {
                return None;
            };
            parts.push(part.to_string_lossy());
        }
        Some(parts.join("/"))
    }

    /// `path` with its nearest existing ancestor canonicalised and the
    /// components below it (including the last) kept as they are.
    fn canonicalize_ancestor(path: &Path) -> Option<PathBuf> {
        let mut tail = Vec::new();
        let mut base = path;
        loop {
            tail.push(base.file_name()?);
            base = base.parent()?;
            if let Ok(mut canonical) = base.canonicalize() {
                canonical.extend(tail.iter().rev());
                return Some(canonical);
            }
        }
    }

    fn rel_path(&self, path: &Path) -> Option<String> {
        self.relative(path).filter(|rel| !rel.is_empty())
    }

    /// Metadata of `root/rel` without following symlinks. `None` when it is
    /// missing or any component (the last included) is a symlink, so a link
    /// inside the tree never exposes files outside it.
    fn lstat(&self, rel: &str) -> Option<std::fs::Metadata> {
        let mut path = self.root.clone();
        let mut meta = std::fs::symlink_metadata(&path).ok()?;
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            path.push(part);
            meta = std::fs::symlink_metadata(&path).ok()?;
            if meta.file_type().is_symlink() {
                return None;
            }
        }
        Some(meta)
    }

    /// Whether a raw event path can affect a watched file. Paths outside the
    /// root, hidden paths and files the include/exclude filter rejects are
    /// dropped so they neither extend the debounce nor enter the batch. A
    /// directory, or a vanished path with tracked files under it, is kept:
    /// it can hold admitted files.
    fn is_relevant(&self, path: &Path) -> bool {
        let Some(rel) = self.relative(path) else {
            return false;
        };
        if rel.is_empty() || self.filter.admits(&rel) {
            return true;
        }
        if is_hidden(&rel) {
            return false;
        }
        match self.lstat(&rel) {
            Some(meta) => meta.is_dir(),
            None => {
                let prefix = format!("{rel}/");
                self.hashes.keys().any(|k| k.starts_with(&prefix))
            }
        }
    }

    /// Change fingerprint of a regular file, plus its text when the canvas
    /// mirror consumes it (`None` otherwise, or when the file is over
    /// [`MAX_READ_BYTES`]). Oversized files are not read; their size and
    /// mtime stand in for the content hash.
    async fn read_file(
        &self,
        full: &Path,
        meta: &std::fs::Metadata,
    ) -> Option<(u64, Option<String>)> {
        if meta.len() <= MAX_READ_BYTES {
            let file = tokio::fs::File::open(full).await.ok()?;
            let mut bytes = Vec::new();
            file.take(MAX_READ_BYTES + 1)
                .read_to_end(&mut bytes)
                .await
                .ok()?;
            // Re-check: the file may have grown since `meta` was taken.
            if bytes.len() as u64 <= MAX_READ_BYTES {
                let hash = content_hash(&bytes);
                let text = self.mirror.is_some().then(|| {
                    String::from_utf8(bytes)
                        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
                });
                return Some((hash, text));
            }
        }
        Some((metadata_hash(meta), None))
    }

    /// Recursively list regular files under `dir`. Hidden entries and
    /// symlinks are skipped (`DirEntry::file_type` does not follow links).
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                Self::walk(&entry.path(), out);
            } else if ft.is_file() {
                out.push(entry.path());
            }
        }
    }

    /// Process a batch of raw paths from notify (or the initial walk).
    /// Returns the effective changes, in path order.
    pub async fn process(&mut self, raw: Vec<PathBuf>, fire_hooks: bool) -> Vec<FileChangeEvent> {
        let mut candidates: BTreeSet<String> = BTreeSet::new();
        for path in raw {
            let Some(rel) = self.relative(&path) else {
                continue;
            };
            match self.lstat(&rel) {
                Some(meta) if meta.is_dir() => {
                    let mut files = Vec::new();
                    Self::walk(&self.root.join(&rel), &mut files);
                    candidates.extend(files.iter().filter_map(|f| self.rel_path(f)));
                }
                Some(_) => {
                    candidates.insert(rel);
                }
                // Gone, or replaced by a symlink. A removed directory only
                // reports itself: expand to the tracked files under it.
                None if !rel.is_empty() => {
                    let prefix = format!("{rel}/");
                    candidates.extend(
                        self.hashes
                            .keys()
                            .filter(|k| k.starts_with(&prefix))
                            .cloned(),
                    );
                    candidates.insert(rel);
                }
                None => {}
            }
        }

        let mut events = Vec::new();
        for rel in candidates {
            if !self.filter.admits(&rel) {
                continue;
            }
            let full = self.root.join(&rel);
            let file = self.lstat(&rel).filter(std::fs::Metadata::is_file);
            let (kind, content) = if let Some(meta) = file {
                let Some((hash, content)) = self.read_file(&full, &meta).await else {
                    continue;
                };
                if self.hashes.insert(rel.clone(), hash) == Some(hash) {
                    continue; // touched/rewritten with identical content
                }
                if content.is_none() && self.mirror.is_some() {
                    log_warn(
                        &self.name,
                        "file watcher: document too large for the canvas; not mirrored",
                        serde_json::json!({"rel_path": rel, "bytes": meta.len()}),
                    );
                }
                (FileChangeKind::Changed, content)
            } else if self.hashes.remove(&rel).is_some() {
                (FileChangeKind::Removed, None)
            } else {
                continue;
            };

            if let Some(mirror) = self.mirror.as_mut() {
                mirror.apply(&self.name, &self.root_name, &rel, content.as_deref());
            }
            events.push(FileChangeEvent {
                watcher: self.name.clone(),
                root: self.root.clone(),
                path: full,
                rel_path: rel,
                kind,
            });
        }

        if let Some(mirror) = self.mirror.as_mut() {
            mirror.refresh_index(&self.name, &self.root_name);
        }
        if fire_hooks && let Some(hooks) = &self.hooks {
            for event in &events {
                hooks.fire_file_changed(event).await;
            }
        }
        events
    }

    /// Initial pass over every existing file (actions only, no hooks).
    pub async fn sync_all(&mut self) -> usize {
        let root = self.root.clone();
        self.process(vec![root], false).await.len()
    }

    /// Wait for a relevant change, then collect relevant paths until the tree
    /// has been quiet for `debounce`, or at most [`MAX_DEBOUNCE_PERIODS`]
    /// debounce periods. `None` once `cancel` fires or the channel closes.
    async fn next_batch(
        &self,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<PathBuf>,
        cancel: &CancellationToken,
    ) -> Option<BTreeSet<PathBuf>> {
        let first = loop {
            let p = tokio::select! {
                () = cancel.cancelled() => return None,
                p = rx.recv() => p?,
            };
            if self.is_relevant(&p) {
                break p;
            }
        };
        let mut batch = BTreeSet::from([first]);
        let now = tokio::time::Instant::now();
        let deadline = now + self.debounce * MAX_DEBOUNCE_PERIODS;
        let mut quiet_at = now + self.debounce;
        loop {
            tokio::select! {
                () = cancel.cancelled() => return None,
                () = tokio::time::sleep_until(quiet_at.min(deadline)) => break,
                p = rx.recv() => match p {
                    Some(p) if self.is_relevant(&p) => {
                        batch.insert(p);
                        quiet_at = tokio::time::Instant::now() + self.debounce;
                    }
                    Some(_) => {}
                    None => break,
                },
            }
        }
        Some(batch)
    }

    /// Watch until `cancel` fires. Errors only on setup failure.
    pub async fn run(mut self, cancel: CancellationToken) -> Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res
                && !matches!(event.kind, EventKind::Access(_))
            {
                for p in event.paths {
                    let _ = tx.send(p);
                }
            }
        })
        .context("creating filesystem watcher")?;
        watcher
            .watch(&self.root, RecursiveMode::Recursive)
            .with_context(|| format!("watching {}", self.root.display()))?;

        if self.sync_on_start {
            let n = self.sync_all().await;
            log_info(
                &self.name,
                "file watcher: initial sync done",
                serde_json::json!({"root": self.root, "files": n}),
            );
        } else {
            // Seed hashes so the first real edit is detected as a change
            // and untouched files are not reported.
            let mirror = self.mirror.take();
            let root = self.root.clone();
            self.process(vec![root], false).await;
            self.mirror = mirror;
        }
        log_info(
            &self.name,
            "file watcher started",
            serde_json::json!({"root": self.root}),
        );

        while let Some(batch) = self.next_batch(&mut rx, &cancel).await {
            let events = self.process(batch.into_iter().collect(), true).await;
            if !events.is_empty() {
                log_info(
                    &self.name,
                    "file watcher: changes processed",
                    serde_json::json!({
                        "changes": events
                            .iter()
                            .map(|e| format!("{} {}", e.kind.as_str(), e.rel_path))
                            .collect::<Vec<_>>(),
                    }),
                );
            }
        }
        drop(watcher);
        Ok(())
    }
}

/// Spawn every enabled `[file_watchers.*]` entry. Invalid entries are logged
/// and skipped so one bad watcher cannot take the daemon down.
pub fn spawn_all(
    watchers: &HashMap<String, FileWatcherConfig>,
    canvas_store: Option<CanvasStore>,
    hooks: Option<Arc<HookRunner>>,
    cancel: CancellationToken,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut names: Vec<&String> = watchers.keys().collect();
    names.sort();
    let mut handles = Vec::new();
    for name in names {
        let cfg = &watchers[name];
        if !cfg.enabled {
            continue;
        }
        match FileWatcher::new(name, cfg, canvas_store.clone(), hooks.clone()) {
            Ok(w) => {
                let cancel = cancel.clone();
                let name = name.clone();
                handles.push(zeroclaw_spawn::spawn!(async move {
                    if let Err(e) = w.run(cancel).await {
                        log_warn(
                            &name,
                            "file watcher stopped with an error",
                            serde_json::json!({"error": format!("{e:#}")}),
                        );
                    }
                }));
            }
            Err(e) => log_warn(
                name,
                "file watcher configuration is invalid; watcher disabled",
                serde_json::json!({"error": format!("{e:#}")}),
            ),
        }
    }
    handles
}

#[cfg(test)]
mod tests;
