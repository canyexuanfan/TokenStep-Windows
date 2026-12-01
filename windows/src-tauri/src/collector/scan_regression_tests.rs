// ── 0.1.13 regression tests: the Codex scan around the ingest engine ──────
// (engine-level properties live in codex.rs `tests`)
// 1. a scan cut off by its deadline never blanks what is already cached
// 2. the serving ladder: a late result applies exactly once; cache while a
//    scan is pending; nothing at all
// 3. cache save point after ALL collectors (late collectors must persist)

use super::*;

const ROLLOUT: &[u8] = include_bytes!("fixtures/codex_sample.jsonl");

fn fixture_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tokenstep-t2-{}-{}", tag, std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let day = dir.join("2026").join("11").join("18");
    fs::create_dir_all(&day).expect("create fixture dirs");
    // Two distinct sessions: same shape, different request ids.
    fs::write(
        day.join("rollout-a.jsonl"),
        String::from_utf8(ROLLOUT.to_vec())
            .expect("fixture is utf-8")
            .replace("resp_", "resp_a_"),
    )
    .expect("write a");
    fs::write(
        day.join("rollout-b.jsonl"),
        String::from_utf8(ROLLOUT.to_vec())
            .expect("fixture is utf-8")
            .replace("resp_", "resp_b_"),
    )
    .expect("write b");
    dir
}

fn scan(cache: &CollectorCache, root: &Path, scope: CodexScanScope<'_>) -> CodexScanResult {
    let roots = vec![root.to_path_buf()];
    codex_scan(
        &codex_states(cache),
        CodexScanScope {
            roots_override: Some(&roots),
            ..scope
        },
    )
}

/// The pending-result slot is process-wide. Tests that go through
/// `collect_codex` take this lock and start from an empty slot, so parallel
/// tests cannot hand each other their results.
fn lock_pending_slot() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    *CODEX_SCAN_PENDING.lock().expect("pending slot") = None;
    guard
}

fn day_dir(root: &Path) -> PathBuf {
    root.join("2026").join("11").join("18")
}

/// A pass that runs out of budget must leave every cached rollout visible.
/// Each attribution-rules change used to blank whatever the re-parse had not
/// reached yet — days of history missing for as long as the backlog lasted.
#[test]
fn scan_cut_off_by_deadline_keeps_cached_rollouts_visible() {
    let _slot = lock_pending_slot();
    let root = fixture_root("deadline");
    let a = day_dir(&root).join("rollout-a.jsonl");
    let b = day_dir(&root).join("rollout-b.jsonl");
    let mut cache = CollectorCache::default();

    // File A was parsed earlier and is unchanged; B was never reached.
    let (mut dedup, mut drift) = (CodexDedup::default(), CodexDrift::default());
    let key = a.to_string_lossy().to_string();
    let op = codex_read_file(&a, &key, None, &mut dedup, &mut drift).expect("read a");
    codex_apply(&mut cache, vec![op]);
    let before = codex_cached_records(&cache).0.len();
    assert_eq!(before, 3);

    let expired = CodexScanScope {
        walk_deadline_override: None,
        parse_deadline_override: Some(
            std::time::Instant::now() - std::time::Duration::from_secs(1),
        ),
        ..Default::default()
    };
    let result = scan(&cache, &root, expired);
    assert!(result.timed_out, "an expired budget must report timed_out");
    assert!(result.ops.is_empty(), "nothing was read");
    assert_eq!(
        result.live_paths.len(),
        2,
        "both files were listed (the walk was live)"
    );
    assert!(!result.drift.suspicious());
    codex_apply_result(&mut cache, result);

    let (records, info) = collect_codex(&mut cache);
    assert_eq!(
        records.len(),
        before,
        "the pass that ran out of time serves what is cached"
    );
    assert_eq!(info.status.as_deref(), Some("cached_scan_timeout"));
    assert!(cache.files.contains_key(&key), "the cached entry survives");
    let b_key = b.to_string_lossy().to_string();
    assert!(
        !cache.files.contains_key(&b_key),
        "the file that was never reached has no entry yet"
    );

    // The next pass has its budget back and reaches B.
    let result = scan(&cache, &root, CodexScanScope::default());
    assert!(!result.timed_out);
    codex_apply_result(&mut cache, result);
    let (records, info) = collect_codex(&mut cache);
    assert_eq!(records.len(), before * 2, "both rollouts now");
    assert_eq!(info.status.as_deref(), Some("cached_scan_timeout"));
    let _ = fs::remove_dir_all(&root);
}

/// Only a pass that got through the whole tree may drop entries whose file is
/// gone.
#[test]
fn complete_pass_reads_new_rollouts_and_prunes_deleted_ones() {
    let root = fixture_root("prune");
    let a = day_dir(&root).join("rollout-a.jsonl");
    let b = day_dir(&root).join("rollout-b.jsonl");
    let mut cache = CollectorCache::default();

    let result = scan(&cache, &root, CodexScanScope::default());
    assert!(!result.timed_out);
    assert!(!result.drift.suspicious());
    codex_apply_result(&mut cache, result);
    assert_eq!(
        codex_cached_records(&cache).0.len(),
        6,
        "three requests per rollout"
    );

    fs::remove_file(&b).expect("delete b");
    let result = scan(&cache, &root, CodexScanScope::default());
    assert!(!result.timed_out);
    codex_apply_result(&mut cache, result);
    let (a_key, b_key) = (
        a.to_string_lossy().to_string(),
        b.to_string_lossy().to_string(),
    );
    assert!(cache.files.contains_key(&a_key));
    assert!(
        !cache.files.contains_key(&b_key),
        "a deleted rollout is pruned"
    );
    assert_eq!(codex_cached_records(&cache).0.len(), 3);
    let _ = fs::remove_dir_all(&root);
}

/// The walker lists compressed rollouts next to plain ones, and nothing else.
#[test]
fn walker_lists_plain_and_compressed_rollouts() {
    let root = fixture_root("walk");
    fs::write(
        day_dir(&root).join("rollout-c.jsonl.zst"),
        include_bytes!("fixtures/codex_sample.jsonl.zst"),
    )
    .expect("write archive");
    fs::write(day_dir(&root).join("notes.txt"), "not a rollout").expect("write noise");
    fs::write(day_dir(&root).join("image.zst"), [0x28, 0xB5, 0x2F, 0xFD]).expect("write other zst");

    let (files, timed_out) = jsonl_files_under_budget(
        &root,
        std::time::Instant::now() + std::time::Duration::from_secs(5),
    );
    assert!(!timed_out);
    let names: BTreeSet<String> = files
        .iter()
        .map(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string()
        })
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "rollout-a.jsonl".to_string(),
            "rollout-b.jsonl".to_string(),
            "rollout-c.jsonl.zst".to_string()
        ])
    );
    assert!(is_codex_rollout(Path::new("x/rollout-1.jsonl")));
    assert!(is_codex_rollout(Path::new("x/rollout-1.jsonl.zst")));
    assert!(!is_codex_rollout(Path::new("x/archive.zst")));
    let _ = fs::remove_dir_all(&root);
}

/// The serving ladder, one body because the pending slot is shared across
/// parallel tests:
///   2a a scan result that landed after its pass stopped waiting is applied
///      on the next pass — exactly once, never replayed;
///   2b no result and nothing cached → `degraded_scan_timeout`.
#[test]
fn serving_ladder_applies_a_late_result_once() {
    let _slot = lock_pending_slot();
    let root = fixture_root("ladder");
    let mut cache = CollectorCache::default();

    // 2a: a finished scan nobody has folded in yet.
    let result = scan(&cache, &root, CodexScanScope::default());
    assert_eq!(result.ops.len(), 2);
    *CODEX_SCAN_PENDING.lock().expect("pending slot") = Some(result);
    let (records, info) = collect_codex(&mut cache);
    assert_eq!(records.len(), 6, "both rollouts");
    assert_eq!(info.status.as_deref(), Some("ok"));
    assert!(
        CODEX_SCAN_PENDING.lock().expect("pending slot").is_none(),
        "taken, not left behind"
    );

    // The next pass has no new result: the same records, nothing doubled.
    let (records, info) = collect_codex(&mut cache);
    assert_eq!(records.len(), 6, "a result is never applied twice");
    assert_eq!(info.status.as_deref(), Some("cached_scan_timeout"));

    // 2b: nothing anywhere.
    let mut empty = CollectorCache::default();
    let (records, info) = collect_codex(&mut empty);
    assert!(records.is_empty());
    assert_eq!(info.status.as_deref(), Some("degraded_scan_timeout"));
    let _ = fs::remove_dir_all(&root);
}

/// Cache save point: exactly ONE `save_cache(&cache);` inside collect(),
/// positioned AFTER the last `sources.insert` (so the late collectors —
/// MiniMax/DSH/Antigravity — persist) and BEFORE `aggregate(...)`.
/// Plus a save→load round trip on the cache structs.
#[test]
fn cache_save_point_sits_after_all_collectors() {
    const SRC: &str = include_str!("../collector.rs");
    let marker = "save_cache(&cache);";
    let occurrences = SRC.matches(marker).count();
    assert_eq!(occurrences, 1, "exactly one cache save per collect pass");
    let save_pos = SRC.find(marker).expect("save present");
    let last_insert = SRC
        .rfind("sources.insert(")
        .expect("sources inserts present");
    let aggregate_pos = SRC
        .find("aggregate(records, &pricing_data, sources)")
        .expect("aggregate call present");
    assert!(
        last_insert < save_pos,
        "cache save must come after the LAST sources.insert"
    );
    assert!(
        save_pos < aggregate_pos,
        "cache save must come before aggregate()"
    );

    // Round trip: codex + cursor entries survive a serde cycle untouched,
    // including the fields the Codex engine resumes from.
    let mut cache = CollectorCache::default();
    cache.files.insert(
        "a.jsonl".into(),
        CachedUsageFile {
            tool: "Codex".into(),
            size: 10,
            mtime: 1.0,
            records: vec![CachedRecord::from(&UsageRecord {
                date: "2026-11-18".into(),
                timestamp: None,
                tool: "Codex".into(),
                model: "gpt-x".into(),
                usage: TokenUsageCounts {
                    input_tokens: 7,
                    output_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 2,
                    reasoning_output_tokens: 0,
                    total_tokens: 7,
                },
                cost_usd: None,
            })],
            scan_offset: 10,
            codex_session: Some("sess-fixture".into()),
            codex_parent_session: None,
            codex_created_at: Some(1_794_000_000.0),
            codex_anchors: vec![],
            cursor_est_rev: None,
            model_rev: Some(super::codex::CODEX_MODEL_REV),
            codex_tur_era: true,
        },
    );
    cache.files.insert(
        "cursor.jsonl".into(),
        CachedUsageFile {
            tool: "Cursor".into(),
            size: 5,
            mtime: 1.0,
            records: vec![CachedRecord {
                date: "2026-11-18".into(),
                timestamp: None,
                tool: "Cursor".into(),
                model: "grok-4.6".into(),
                usage: TokenUsageCounts {
                    input_tokens: 7,
                    output_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    reasoning_output_tokens: 0,
                    total_tokens: 7,
                },
                cost_usd: None,
            }],
            scan_offset: 0,
            codex_session: None,
            codex_parent_session: None,
            codex_created_at: None,
            codex_anchors: vec![],
            cursor_est_rev: None,
            model_rev: None,
            codex_tur_era: false,
        },
    );
    let text = serde_json::to_string(&cache).expect("serialize cache");
    let loaded: CollectorCache = serde_json::from_str(&text).expect("parse cache");
    assert_eq!(loaded.files.len(), 2);
    assert_eq!(loaded.files["a.jsonl"].tool, "Codex");
    assert_eq!(loaded.files["a.jsonl"].records[0].usage.total_tokens, 7);
    assert!(loaded.files["a.jsonl"].codex_tur_era);
    let states = codex_states(&loaded);
    let state = &states["a.jsonl"];
    assert_eq!(state.scan_offset, 10);
    assert_eq!(
        state.resume.model, "gpt-x",
        "the last known model resumes with the tail"
    );
    assert!(state.resume.tur_era);
    assert!(!state.resume.session_id.is_empty());
    assert_eq!(loaded.files["cursor.jsonl"].tool, "Cursor");
    assert!(!loaded.files["cursor.jsonl"].codex_tur_era);
}
