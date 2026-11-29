use super::*;

fn cfg(root: &Path) -> FileWatcherConfig {
    FileWatcherConfig {
        path: root.display().to_string(),
        include: vec!["**/*.md".to_string()],
        exclude: vec!["people/_template.md".to_string()],
        debounce_ms: 100,
        canvas: FileWatcherCanvasConfig {
            enabled: true,
            index_canvas_id: "procedures".to_string(),
            link_base_url: "https://sb/".to_string(),
            header_template: "*Mirror of {path} · synced {synced} · [edit]({url})*".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "zc-fw-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(dir.join("procedures/wedding")).unwrap();
    std::fs::create_dir_all(dir.join("procedures/people")).unwrap();
    std::fs::create_dir_all(dir.join("procedures/.git")).unwrap();
    dir.join("procedures")
}

fn content(store: &CanvasStore, id: &str) -> Option<String> {
    store.snapshot(id).map(|f| f.content)
}

#[test]
fn filter_skips_hidden_and_excluded() {
    let f = PathFilter::new(&["**/*.md".into()], &["people/_template.md".into()]).unwrap();
    assert!(f.admits("README.md"));
    assert!(f.admits("wedding/nz.md"));
    assert!(!f.admits("people/_template.md"));
    assert!(!f.admits(".git/x.md"));
    assert!(!f.admits("wedding/.nz.md.swp"));
    assert!(!f.admits("notes.txt"));
}

#[tokio::test]
async fn sync_change_and_remove_drive_the_canvas() {
    let root = tempdir("sync");
    std::fs::write(
        root.join("README.md"),
        "# Procedures\n\nSee [nz](wedding/nz.md).\n",
    )
    .unwrap();
    std::fs::write(root.join("wedding/nz.md"), "# NZ\n\nBorland Lodge\n").unwrap();
    std::fs::write(root.join("people/_template.md"), "# Template\n\nx\n").unwrap();
    std::fs::write(root.join("stub.md"), "# Stub\n\n").unwrap();
    std::fs::write(root.join(".git/HEAD.md"), "# no\n\nx\n").unwrap();

    let store = CanvasStore::new();
    let mut w = FileWatcher::new("docs", &cfg(&root), Some(store.clone()), None).unwrap();
    assert_eq!(
        w.sync_all().await,
        3,
        "README, nz, stub; nothing hidden/excluded"
    );

    let readme = content(&store, "procedures-readme").expect("root README mirrored");
    assert!(readme.starts_with("# Procedures\n*Mirror of procedures/README.md · synced "));
    assert!(readme.contains("[edit](https://sb/README)"));
    assert!(readme.contains("[nz](https://sb/wedding/nz)"));
    assert!(
        content(&store, "wedding-nz")
            .unwrap()
            .contains("Borland Lodge")
    );
    assert!(content(&store, "stub").is_none(), "stubs are skipped");
    assert!(content(&store, "people-_template").is_none(), "excluded");
    let index = content(&store, "procedures").expect("index");
    assert!(index.contains("2 docs"));
    assert!(index.contains("[NZ](https://sb/wedding/nz)"));

    // Identical rewrite: no event.
    std::fs::write(root.join("wedding/nz.md"), "# NZ\n\nBorland Lodge\n").unwrap();
    assert!(
        w.process(vec![root.join("wedding/nz.md")], true)
            .await
            .is_empty()
    );

    // Edit.
    std::fs::write(
        root.join("wedding/nz.md"),
        "# NZ\n\nBorland Lodge, 13 Feb\n",
    )
    .unwrap();
    let ev = w.process(vec![root.join("wedding/nz.md")], true).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].kind, FileChangeKind::Changed);
    assert!(content(&store, "wedding-nz").unwrap().contains("13 Feb"));

    // Directory removal clears every mirrored doc under it.
    std::fs::remove_dir_all(root.join("wedding")).unwrap();
    let ev = w.process(vec![root.join("wedding")], true).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].rel_path, "wedding/nz.md");
    assert_eq!(ev[0].kind, FileChangeKind::Removed);
    assert!(content(&store, "wedding-nz").is_none());
    assert!(content(&store, "procedures").unwrap().contains("1 docs"));

    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[derive(Default)]
struct Recorder(std::sync::Mutex<Vec<String>>);

struct RecorderHook(Arc<Recorder>);

#[async_trait::async_trait]
impl zeroclaw_api::hook::HookHandler for RecorderHook {
    fn name(&self) -> &str {
        "recorder"
    }
    async fn on_file_changed(&self, e: &FileChangeEvent) {
        self.0
            .0
            .lock()
            .unwrap()
            .push(format!("{}:{}:{}", e.watcher, e.kind.as_str(), e.rel_path));
    }
}

#[tokio::test]
async fn live_watch_debounces_and_fires_hooks() {
    let root = tempdir("live");
    let rec = Arc::new(Recorder::default());
    let mut runner = HookRunner::new();
    runner.register(Box::new(RecorderHook(Arc::clone(&rec))));
    let store = CanvasStore::new();
    let w = FileWatcher::new(
        "docs",
        &cfg(&root),
        Some(store.clone()),
        Some(Arc::new(runner)),
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let run = w.run(cancel.clone());
    let handle = zeroclaw_spawn::spawn!(run);
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Editor-style save: write a temp file, then rename over the target.
    for i in 0..3 {
        let tmp = root.join(format!("wedding/.nz.md.tmp{i}"));
        std::fs::write(&tmp, format!("# NZ\n\nrev {i}\n")).unwrap();
        std::fs::rename(&tmp, root.join("wedding/nz.md")).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(800)).await;

    assert_eq!(
        rec.0.lock().unwrap().clone(),
        vec!["docs:changed:wedding/nz.md".to_string()],
        "a burst of saves yields one debounced event"
    );
    assert!(content(&store, "wedding-nz").unwrap().contains("rev 2"));

    cancel.cancel();
    handle.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

/// A symlink inside the root (to a directory or a file outside it) is never
/// followed: not by the initial walk, and not by an event on it.
#[cfg(unix)]
#[tokio::test]
async fn symlinks_inside_the_root_are_never_read() {
    let root = tempdir("symlink");
    let outside = root.parent().unwrap().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.md"), "# Secret\n\nid_rsa\n").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("keys")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.md"), root.join("alias.md")).unwrap();
    std::fs::write(root.join("wedding/nz.md"), "# NZ\n\nBorland Lodge\n").unwrap();

    let store = CanvasStore::new();
    let mut w = FileWatcher::new("docs", &cfg(&root), Some(store.clone()), None).unwrap();
    assert_eq!(w.sync_all().await, 1, "only the regular file");

    let ev = w
        .process(
            vec![
                root.join("keys"),
                root.join("keys/secret.md"),
                root.join("alias.md"),
            ],
            true,
        )
        .await;
    assert!(ev.is_empty(), "symlinked dir/file must not be read: {ev:?}");

    // A tracked file replaced by a symlink is gone, not followed.
    std::fs::remove_file(root.join("wedding/nz.md")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.md"), root.join("wedding/nz.md")).unwrap();
    let ev = w.process(vec![root.join("wedding/nz.md")], true).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].kind, FileChangeKind::Removed);
    assert!(content(&store, "wedding-nz").is_none());

    for id in ["keys-secret", "alias", "wedding-nz"] {
        assert!(content(&store, id).is_none(), "{id} must not be mirrored");
    }
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

/// Events can name the root through a non-canonical path (a symlinked
/// ancestor, `/var` vs `/private/var` on macOS); they still resolve.
#[cfg(unix)]
#[tokio::test]
async fn non_canonical_event_paths_resolve_to_the_root() {
    let real = tempdir("noncanon");
    let link = real.parent().unwrap().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    std::fs::write(real.join("wedding/nz.md"), "# NZ\n\nBorland Lodge\n").unwrap();

    let store = CanvasStore::new();
    let mut w = FileWatcher::new("docs", &cfg(&link), Some(store.clone()), None).unwrap();
    w.sync_all().await;

    std::fs::write(real.join("wedding/nz.md"), "# NZ\n\n13 Feb\n").unwrap();
    let ev = w.process(vec![link.join("wedding/nz.md")], true).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].rel_path, "wedding/nz.md");

    std::fs::remove_dir_all(real.join("wedding")).unwrap();
    let ev = w.process(vec![link.join("wedding")], true).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].kind, FileChangeKind::Removed);
    assert!(content(&store, "wedding-nz").is_none());
    let _ = std::fs::remove_dir_all(real.parent().unwrap());
}

#[tokio::test]
async fn colliding_canvas_ids_get_distinct_canvases() {
    let root = tempdir("collide");
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::create_dir_all(root.join("notes")).unwrap();
    std::fs::write(root.join("a/b.md"), "# AB nested\n\nnested\n").unwrap();
    std::fs::write(root.join("a-b.md"), "# AB flat\n\nflat\n").unwrap();
    std::fs::write(root.join("notes/README.md"), "# Notes dir\n\ndir\n").unwrap();
    std::fs::write(root.join("notes.md"), "# Notes file\n\nfile\n").unwrap();
    // Same id as the index canvas.
    std::fs::write(root.join("procedures.md"), "# Not the index\n\ndoc\n").unwrap();

    let store = CanvasStore::new();
    let mut w = FileWatcher::new("docs", &cfg(&root), Some(store.clone()), None).unwrap();
    assert_eq!(w.sync_all().await, 5);

    // Path order decides who keeps the conventional id.
    assert!(content(&store, "a-b").unwrap().contains("flat"));
    assert!(content(&store, "a-b-2").unwrap().contains("nested"));
    assert!(content(&store, "notes").unwrap().contains("Notes file"));
    assert!(content(&store, "notes-2").unwrap().contains("Notes dir"));
    assert!(
        content(&store, "procedures-2")
            .unwrap()
            .contains("Not the index")
    );
    let index = content(&store, "procedures").unwrap();
    assert!(index.contains("5 docs"), "the index keeps its id: {index}");
    assert!(index.contains("`a/b.md` → canvas `a-b-2`"));

    // Removing one document clears only its own canvas.
    std::fs::remove_file(root.join("a-b.md")).unwrap();
    let ev = w.process(vec![root.join("a-b.md")], true).await;
    assert_eq!(ev.len(), 1);
    assert!(content(&store, "a-b").is_none());
    assert!(content(&store, "a-b-2").unwrap().contains("nested"));

    // An edit keeps the document on the id it was given.
    std::fs::write(root.join("a/b.md"), "# AB nested\n\nedited\n").unwrap();
    w.process(vec![root.join("a/b.md")], true).await;
    assert!(content(&store, "a-b-2").unwrap().contains("edited"));
    assert!(content(&store, "a-b").is_none());
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[tokio::test]
async fn oversized_files_are_not_read_but_still_tracked() {
    let root = tempdir("big");
    let cap = usize::try_from(MAX_READ_BYTES).unwrap();
    std::fs::write(root.join("big.md"), "# Big\n\nsmall for now\n").unwrap();
    let store = CanvasStore::new();
    let mut w = FileWatcher::new("docs", &cfg(&root), Some(store.clone()), None).unwrap();
    w.sync_all().await;
    assert!(content(&store, "big").is_some());

    // Grows past the cap: a change event, and the stale canvas is cleared.
    std::fs::write(root.join("big.md"), format!("# Big\n\n{}", "x".repeat(cap))).unwrap();
    let ev = w.process(vec![root.join("big.md")], true).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].kind, FileChangeKind::Changed);
    assert!(content(&store, "big").is_none());

    // Further growth is still detected (size/mtime fingerprint).
    std::fs::write(
        root.join("big.md"),
        format!("# Big\n\n{}", "y".repeat(cap + 10)),
    )
    .unwrap();
    assert_eq!(w.process(vec![root.join("big.md")], true).await.len(), 1);

    // Back under the cap: mirrored again.
    std::fs::write(root.join("big.md"), "# Big\n\nsmall again\n").unwrap();
    assert_eq!(w.process(vec![root.join("big.md")], true).await.len(), 1);
    assert!(content(&store, "big").unwrap().contains("small again"));
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

/// Feed `path` into `tx` every `every` until the receiver is gone.
fn spam(tx: tokio::sync::mpsc::UnboundedSender<PathBuf>, path: PathBuf, every: Duration) {
    zeroclaw_spawn::spawn!(async move {
        loop {
            tokio::time::sleep(every).await;
            if tx.send(path.clone()).is_err() {
                break;
            }
        }
    });
}

#[tokio::test(start_paused = true)]
async fn ignored_paths_do_not_extend_the_debounce() {
    let root = tempdir("ignored");
    let w = FileWatcher::new("docs", &cfg(&root), None, None).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    // Hidden, excluded and non-matching paths alone never start a batch...
    for p in [".git/index", "people/_template.md", "notes.txt"] {
        tx.send(w.root.join(p)).unwrap();
    }
    tx.send(w.root.join("wedding/nz.md")).unwrap();
    // ...and keep arriving without delaying the flush.
    spam(
        tx.clone(),
        w.root.join(".git/index"),
        Duration::from_millis(20),
    );

    let start = tokio::time::Instant::now();
    let batch = w.next_batch(&mut rx, &cancel).await.unwrap();
    assert_eq!(
        batch.into_iter().collect::<Vec<_>>(),
        vec![w.root.join("wedding/nz.md")]
    );
    assert!(
        start.elapsed() < Duration::from_millis(150),
        "{:?}",
        start.elapsed()
    );
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[tokio::test(start_paused = true)]
async fn continuous_changes_flush_at_the_deadline() {
    let root = tempdir("deadline");
    let w = FileWatcher::new("docs", &cfg(&root), None, None).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    tx.send(w.root.join("wedding/nz.md")).unwrap();
    // Faster than the 100 ms debounce: never quiet.
    spam(
        tx.clone(),
        w.root.join("wedding/nz.md"),
        Duration::from_millis(30),
    );

    let start = tokio::time::Instant::now();
    let batch = w.next_batch(&mut rx, &cancel).await.unwrap();
    let max = w.debounce * MAX_DEBOUNCE_PERIODS;
    assert!(
        start.elapsed() >= max && start.elapsed() < max + w.debounce,
        "{:?}",
        start.elapsed()
    );
    assert_eq!(batch.len(), 1, "repeated paths are deduplicated");
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}
