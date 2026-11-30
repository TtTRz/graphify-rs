//! File watching and auto-rebuild for graphify.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use notify::RecursiveMode;
use notify_debouncer_mini::new_debouncer;
use thiserror::Error;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

const DEBOUNCE_DURATION: Duration = Duration::from_secs(3);

const IGNORE_PATTERNS: &[&str] = &[
    ".git",
    "node_modules",
    "__pycache__",
    ".pyc",
    "target",
    "graphify-rs-out",
    ".DS_Store",
];

#[derive(Debug, Error)]
pub enum WatchError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("notify error: {0}")]
    Notify(#[from] notify::Error),

    #[error("watch setup failed: {0}")]
    Setup(String),

    #[error("rebuild failed: {0}")]
    Rebuild(String),
}

/// Rebuild callback invoked on the initial build and after every debounced change.
///
/// Arguments: `(root, output_dir, changed_files)`. `changed_files` is `None` for the
/// initial build. The default (`watch_directory`) uses the AST-only [`rebuild`];
/// callers that need the full pipeline (config, semantic extraction, export
/// formats) pass their own via [`watch_directory_with`].
pub type RebuildFn =
    Arc<dyn Fn(&Path, &Path, Option<&[PathBuf]>) -> Result<(), WatchError> + Send + Sync>;

/// Check if a path should be ignored based on common patterns.
fn should_ignore(path: &Path) -> bool {
    let path_str = path.to_string_lossy();
    IGNORE_PATTERNS.iter().any(|p| path_str.contains(p))
}

fn filter_changes(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|p| !should_ignore(p))
        .cloned()
        .collect()
}

/// Run the full pipeline: detect -> extract -> build -> cluster -> analyze -> export.
///
/// When `changed_files` is provided, only those files have their cache invalidated
/// before extraction, achieving an incremental rebuild without re-parsing unchanged files.
fn rebuild(
    root: &Path,
    output_dir: &Path,
    changed_files: Option<&[PathBuf]>,
) -> Result<(), WatchError> {
    let cache_dir = output_dir.join("cache");

    if let Some(changed) = changed_files {
        for path in changed {
            let _ = graphify_cache::invalidate_cached(path, root, &cache_dir);
        }
        info!(
            "rebuild: invalidated cache for {} changed file(s)",
            changed.len()
        );
    }

    info!("rebuild: detecting files...");
    let detection = graphify_detect::detect(root);
    info!(
        "rebuild: found {} files (~{} words)",
        detection.total_files, detection.total_words
    );

    let code_files: Vec<PathBuf> = detection
        .files
        .get(&graphify_detect::FileType::Code)
        .map(|v| v.iter().map(|f| root.join(f)).collect())
        .unwrap_or_default();

    if code_files.is_empty() {
        info!("rebuild: no code files found, skipping");
        return Ok(());
    }

    info!(
        "rebuild: extracting AST from {} code files...",
        code_files.len()
    );
    let mut ast_result = graphify_core::model::ExtractionResult::default();
    let mut cache_hits = 0usize;
    let mut errors = 0usize;
    for file_path in &code_files {
        if let Some(cached) = graphify_cache::load_cached_from::<
            graphify_core::model::ExtractionResult,
        >(file_path, root, &cache_dir)
        {
            cache_hits += 1;
            ast_result.nodes.extend(cached.nodes);
            ast_result.edges.extend(cached.edges);
            ast_result.hyperedges.extend(cached.hyperedges);
            continue;
        }
        if let Ok(fresh) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            graphify_extract::extract(std::slice::from_ref(file_path))
        })) {
            let _ = graphify_cache::save_cached_to(file_path, &fresh, root, &cache_dir);
            ast_result.nodes.extend(fresh.nodes);
            ast_result.edges.extend(fresh.edges);
            ast_result.hyperedges.extend(fresh.hyperedges);
        } else {
            errors += 1;
            warn!("rebuild: extraction panicked for {}", file_path.display());
        }
    }
    if cache_hits > 0 {
        info!(
            "rebuild: cache {} hits, {} extracted fresh",
            cache_hits,
            code_files.len() - cache_hits
        );
    }
    if errors > 0 {
        warn!("rebuild: {} file(s) had extraction errors", errors);
    }
    info!(
        "rebuild: Pass 1 (AST): {} nodes, {} edges",
        ast_result.nodes.len(),
        ast_result.edges.len()
    );

    let extractions = vec![ast_result];

    info!("rebuild: building graph...");
    let graph = graphify_build::build(&extractions)
        .map_err(|e| WatchError::Rebuild(format!("build failed: {e}")))?;
    info!(
        "rebuild: graph has {} nodes, {} edges",
        graph.node_count(),
        graph.edge_count()
    );

    info!("rebuild: detecting communities...");
    let communities = graphify_cluster::cluster(&graph);
    let cohesion = graphify_cluster::score_all(&graph, &communities);

    let community_labels: HashMap<usize, String> = communities
        .iter()
        .map(|(cid, nodes)| {
            let label = nodes
                .first()
                .and_then(|id| graph.get_node(id))
                .map_or_else(|| format!("Community {cid}"), |n| n.label.clone());
            (*cid, label)
        })
        .collect();
    info!("rebuild: {} communities detected", communities.len());

    info!("rebuild: analyzing...");
    let god_list = graphify_analyze::god_nodes(&graph, 10);
    let surprise_list = graphify_analyze::surprising_connections(&graph, &communities, 5);
    let questions = graphify_analyze::suggest_questions(&graph, &communities, &community_labels, 7);

    std::fs::create_dir_all(output_dir)
        .map_err(|e| WatchError::Rebuild(format!("create output dir: {e}")))?;

    let _ = graphify_export::export_json(&graph, output_dir);
    let _ = graphify_export::export_html(&graph, &communities, &community_labels, output_dir, None);
    let _ = graphify_export::export_graphml(&graph, output_dir);
    let _ = graphify_export::export_cypher(&graph, output_dir);
    let _ = graphify_export::export_svg(&graph, &communities, output_dir);
    let _ = graphify_export::export_wiki(&graph, &communities, &community_labels, output_dir);

    let token_cost: HashMap<String, usize> =
        HashMap::from([("input".to_string(), 0), ("output".to_string(), 0)]);

    let root_str = root.to_string_lossy();
    if let Ok(report) = graphify_export::generate_report(&graphify_export::ReportInput {
        graph: &graph,
        communities: &communities,
        cohesion_scores: &cohesion,
        community_labels: &community_labels,
        god_nodes: &god_list,
        surprises: &surprise_list,
        detection_method: None,
        token_cost: &token_cost,
        root: &root_str,
        suggested_questions: Some(&questions),
    }) {
        let report_path = output_dir.join("GRAPH_REPORT.md");
        let _ = std::fs::write(&report_path, &report);
    }

    info!("rebuild: done");
    Ok(())
}

/// Watch `root` for file changes and trigger rebuilds into `output_dir`.
///
/// This is an async loop that runs until cancelled. On each batch of
/// debounced file changes, it logs the changed paths and invokes an
/// incremental rebuild (only changed files have their cache invalidated).
///
/// # Arguments
/// * `root` - Directory to watch recursively.
/// * `output_dir` - Where to write rebuild output.
pub async fn watch_directory(root: &Path, output_dir: &Path) -> Result<(), WatchError> {
    watch_directory_with(root, output_dir, Arc::new(rebuild)).await
}

/// Like [`watch_directory`], but runs `rebuild_fn` instead of the built-in
/// AST-only [`rebuild`]. This is how the CLI routes watch through the same
/// pipeline as `build`, so `graphify-rs.toml` (LLM provider, formats, `no_llm`)
/// is honored and doc/paper files get semantic extraction on every rebuild.
pub async fn watch_directory_with(
    root: &Path,
    output_dir: &Path,
    rebuild_fn: RebuildFn,
) -> Result<(), WatchError> {
    let (tx, mut rx) = mpsc::channel::<Vec<PathBuf>>(100);

    let mut debouncer = new_debouncer(
        DEBOUNCE_DURATION,
        move |res: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| match res {
            Ok(events) => {
                let paths: Vec<PathBuf> = events.into_iter().map(|e| e.path).collect();
                if let Err(e) = tx.blocking_send(paths) {
                    warn!("Failed to send watch events: {}", e);
                }
            }
            Err(e) => {
                warn!("Watch error: {}", e);
            }
        },
    )
    .map_err(|e| WatchError::Setup(e.to_string()))?;

    debouncer.watcher().watch(root, RecursiveMode::Recursive)?;

    info!(
        "Watching {} for changes (output: {})",
        root.display(),
        output_dir.display()
    );
    println!("Watching {} for changes...", root.display());

    println!("Running initial build...");
    let root_clone = root.to_path_buf();
    let out_clone = output_dir.to_path_buf();
    let f = Arc::clone(&rebuild_fn);
    match tokio::task::spawn_blocking(move || f(&root_clone, &out_clone, None)).await {
        Ok(Ok(())) => println!("Initial build complete."),
        Ok(Err(e)) => eprintln!("Initial build failed: {e}"),
        Err(e) => eprintln!("Initial build panicked: {e}"),
    }

    while let Some(changed_paths) = rx.recv().await {
        let relevant = filter_changes(&changed_paths);
        if relevant.is_empty() {
            debug!("Ignoring changes in excluded paths");
            continue;
        }

        info!("{} file(s) changed, triggering rebuild...", relevant.len());
        println!("Files changed ({}), triggering rebuild...", relevant.len());

        for p in &relevant {
            debug!("  changed: {}", p.display());
        }

        let root_clone = root.to_path_buf();
        let out_clone = output_dir.to_path_buf();
        let f = Arc::clone(&rebuild_fn);
        match tokio::task::spawn_blocking(move || f(&root_clone, &out_clone, Some(&relevant))).await
        {
            Ok(Ok(())) => println!("Rebuild complete."),
            Ok(Err(e)) => eprintln!("Rebuild failed: {e}"),
            Err(e) => eprintln!("Rebuild panicked: {e}"),
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_ignore_git() {
        assert!(should_ignore(Path::new("/repo/.git/objects/abc")));
        assert!(should_ignore(Path::new("/repo/node_modules/foo.js")));
        assert!(should_ignore(Path::new("/repo/__pycache__/mod.pyc")));
        assert!(should_ignore(Path::new("/repo/target/debug/build")));
        assert!(should_ignore(Path::new("/repo/graphify-rs-out/graph.json")));
    }

    #[test]
    fn test_should_not_ignore_source() {
        assert!(!should_ignore(Path::new("/repo/src/main.rs")));
        assert!(!should_ignore(Path::new("/repo/lib/utils.py")));
        assert!(!should_ignore(Path::new("/repo/README.md")));
    }

    #[test]
    fn test_filter_changes() {
        let paths = vec![
            PathBuf::from("/repo/src/main.rs"),
            PathBuf::from("/repo/.git/HEAD"),
            PathBuf::from("/repo/src/lib.rs"),
            PathBuf::from("/repo/node_modules/foo/index.js"),
        ];
        let filtered = filter_changes(&paths);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.contains(&PathBuf::from("/repo/src/main.rs")));
        assert!(filtered.contains(&PathBuf::from("/repo/src/lib.rs")));
    }

    #[test]
    fn test_filter_changes_all_ignored() {
        let paths = vec![
            PathBuf::from("/repo/.git/HEAD"),
            PathBuf::from("/repo/.DS_Store"),
        ];
        let filtered = filter_changes(&paths);
        assert!(filtered.is_empty());
    }

    #[test]
    fn test_filter_changes_empty() {
        let filtered = filter_changes(&[]);
        assert!(filtered.is_empty());
    }

    /// `watch_directory` delegates to `watch_directory_with(Arc::new(rebuild))`;
    /// if `rebuild`'s signature ever drifts from `RebuildFn`, this fails to compile.
    #[test]
    fn test_default_rebuild_matches_rebuild_fn() {
        let f: RebuildFn = Arc::new(rebuild);
        let dir = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        assert!(f(dir.path(), output.path(), None).is_ok());
    }

    #[test]
    fn test_rebuild_empty_dir() {
        let dir = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let result = rebuild(dir.path(), output.path(), None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_rebuild_with_code_files() {
        let dir = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("main.rs"),
            "fn main() { hello(); }\nfn hello() { println!(\"hi\"); }\n",
        )
        .unwrap();
        std::fs::write(
            src.join("lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .unwrap();

        let result = rebuild(dir.path(), output.path(), None);
        assert!(result.is_ok());

        assert!(output.path().join("graph.json").exists());
        assert!(output.path().join("graph.html").exists());
        assert!(output.path().join("GRAPH_REPORT.md").exists());
    }

    #[test]
    fn test_incremental_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("main.rs"),
            "fn main() { hello(); }\nfn hello() { println!(\"hi\"); }\n",
        )
        .unwrap();

        let result = rebuild(dir.path(), output.path(), None);
        assert!(result.is_ok());

        let changed = vec![src.join("main.rs")];
        let result = rebuild(dir.path(), output.path(), Some(&changed));
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn watch_directory_with_invokes_rebuild_for_initial_and_changed_files() {
        let dir = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let out = output.path().to_path_buf();
        let changed_file = root.join("source.rs");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rebuild_fn: RebuildFn = Arc::new(move |root, out, changed| {
            tx.send((
                root.to_path_buf(),
                out.to_path_buf(),
                changed.map(<[PathBuf]>::to_vec),
            ))
            .unwrap();
            Ok(())
        });
        let watch_root = root.clone();
        let watch_out = out.clone();
        let watcher =
            tokio::spawn(
                async move { watch_directory_with(&watch_root, &watch_out, rebuild_fn).await },
            );

        let initial = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(initial, (root.clone(), out.clone(), None));

        std::fs::write(&changed_file, "fn main() {}").unwrap();
        let changed = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let event = rx.recv().await.unwrap();
                if event
                    .2
                    .as_ref()
                    .is_some_and(|paths| paths.contains(&changed_file))
                {
                    break event;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(changed.0, root);
        assert_eq!(changed.1, out);
        watcher.abort();
    }
}
