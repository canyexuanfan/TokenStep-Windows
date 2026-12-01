//! codex collector — split from collector.rs in 0.1.13 T10 (golden-test guarded).
//!
//! One ingest engine, thin callers (0.1.13, 2026-12 rework; see
//! `questions/Codex统计反复出错-多路径口径漂移与归档压缩不可见排查指南.md`).
//! Every read of a rollout — the background scan, the synchronous recent
//! path, a first full read, an incremental tail read — goes through
//! `codex_ingest`, so no two of them can disagree about what a rollout is
//! worth. Before this rework three hand-copied parsers drifted apart, which
//! is why Codex looked fixed right after each full re-parse and was wrong
//! again days later, once the other paths took over.
//!
//! What a rollout is worth (measured on real files):
//!   - `token_usage_record`: one row per request, absolute usage, unique
//!     `response_id`. Primary source. It includes the compaction requests,
//!     which exist only in this form (~0.6% of tokens).
//!   - `event_msg/token_count` carries a session-cumulative counter. It is
//!     used only where no usage row covers the request: rollouts written
//!     before the CLI started emitting usage rows, and that same prefix in
//!     long-lived sessions. Afterwards the two are ~1:1 twins.
//!   - A fork opens with a verbatim copy of its parent's history, re-stamped
//!     at the fork instant. The parent already counted it, so the burst is
//!     skipped.
//!   - Idle rollouts are compressed to `.jsonl.zst` (same content).

use super::*;

/// Attribution-rules revision for Codex. Bumped whenever the records derived
/// from a rollout change, so cached entries derived by older rules are re-read.
pub(crate) const CODEX_MODEL_REV: i64 = 10;

/// Budget of one background pass over the sessions tree.
const CODEX_SCAN_BUDGET: std::time::Duration = std::time::Duration::from_secs(1800);

/// A scan thread still running this long after it started is treated as
/// stuck on slow storage: the next pass starts a fresh one instead of
/// waiting forever.
pub(crate) const CODEX_SCAN_STUCK_AFTER: std::time::Duration =
    std::time::Duration::from_secs(45 * 60);

/// A compressed archive is parsed for the FIRST time only when its rollout
/// was created within this many days. Older history would have to be held as
/// one record per request (the whole tree is ~5,700 archives), which is a
/// storage redesign of its own; until then the horizon keeps the cache
/// bounded. Anything already cached stays, whatever its age.
const CODEX_COMPRESSED_HISTORY_DAYS: i64 = 90;

/// A fork copies its parent's history into the new rollout, every copied row
/// re-stamped at the fork instant (measured: up to 5,091 rows in 0.42 s).
/// Two distinct requests inside this window after a rollout's own creation
/// cannot be real requests, so they mark a copied-history burst.
const CODEX_COPY_DETECT_WINDOW_SECS: f64 = 0.5;
/// The burst continues while consecutive usage rows stay this close.
/// Measured on 176 real bursts: at most 0.074 s inside, while the first real
/// request after a burst never came sooner than 2.0 s.
const CODEX_COPY_MAX_GAP_SECS: f64 = 0.5;

/// In the usage era a tail with no usage rows but at least this many
/// `token_count` events means the CLI stopped writing usage rows: the chain
/// takes over again.
const CODEX_REGIME_FLIP_MIN_TC: usize = 20;

/// The last chain event before the first usage row is the same request as
/// that row when both describe the same usage this close together.
const CODEX_TWIN_WINDOW_SECS: f64 = 120.0;

/// Synchronous "recent" path: recently modified live rollouts are brought up
/// to date on the refresh thread so the last two days never wait for the
/// background pass.
const CODEX_RECENT_WINDOW_SECS: f64 = 48.0 * 3600.0;
const CODEX_RECENT_MAX_FILES: usize = 24;
/// First full reads and tail reads on the synchronous path are capped: the
/// sessions volume can be slow, and this runs inside the refresh pass.
const CODEX_RECENT_MAX_FULL_BYTES: u64 = 256 * 1024 * 1024;
const CODEX_RECENT_MAX_TAIL_BYTES: u64 = 32 * 1024 * 1024;

// ---------------------------------------------------------------------------
// What the engine needs to resume a rollout, and what it reports
// ---------------------------------------------------------------------------

/// State carried across an incremental boundary. Everything here is derived
/// from the cache entry, so a tail read resumes exactly where the previous
/// read stopped, in any later process.
#[derive(Debug, Clone, Default)]
pub(crate) struct CodexResume {
    /// Model named by the most recent `turn_context`.
    pub model: String,
    /// Last cumulative snapshot seen (`token_count`), for chain deltas.
    pub previous: Option<TokenUsageCounts>,
    /// The rollout has reached its `token_usage_record` era.
    pub tur_era: bool,
    pub session_id: String,
    /// Timestamp of the rollout's own first `session_meta` line.
    pub created_at: Option<f64>,
    /// (input, output) of the last counted usage row — the identity of the
    /// `token_count` twin that may still arrive for it.
    pub last_usage: Option<(i64, i64)>,
    /// Timestamp of the last row skipped as copied history. `Some` only
    /// while a burst is still being read.
    pub copy_burst_ts: Option<f64>,
}

impl CodexResume {
    fn from_entry(e: &CachedUsageFile) -> CodexResume {
        let model = e
            .records
            .iter()
            .rev()
            .find(|c| c.model != "unknown" && !c.model.is_empty())
            .map(|c| c.model.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let last_usage = e
            .records
            .last()
            .filter(|_| e.codex_tur_era)
            .map(|c| (c.usage.input_tokens, c.usage.output_tokens));
        CodexResume {
            model,
            previous: e
                .codex_anchors
                .last()
                .map(|a| a.usage())
                .filter(|u| u.total_tokens > 0),
            tur_era: e.codex_tur_era,
            session_id: e.codex_session.clone().unwrap_or_default(),
            created_at: e.codex_created_at,
            last_usage,
            copy_burst_ts: None,
        }
    }
}

/// What the background scan needs to know about a cached rollout — the resume
/// state plus freshness, without the records.
#[derive(Debug, Clone)]
pub(crate) struct CodexFileState {
    pub resume: CodexResume,
    pub scan_offset: u64,
    pub model_rev: Option<i64>,
    pub size: u64,
    pub mtime: f64,
}

pub(crate) fn codex_states(cache: &CollectorCache) -> BTreeMap<String, CodexFileState> {
    cache
        .files
        .iter()
        .filter(|(_, e)| e.tool == "Codex")
        .map(|(k, e)| {
            (
                k.clone(),
                CodexFileState {
                    resume: CodexResume::from_entry(e),
                    scan_offset: e.scan_offset,
                    model_rev: e.model_rev,
                    size: e.size,
                    mtime: e.mtime,
                },
            )
        })
        .collect()
}

/// Usage the engine could not attribute to a shape it knows. A suspicious
/// counter means the rollout format drifted; the source then reports
/// `format_drift` instead of quietly counting less.
#[derive(Debug, Default, Clone)]
pub(crate) struct CodexDrift {
    /// Usage-shaped lines that did not parse into a record.
    pub malformed_usage_lines: u64,
    /// Lines of an unknown type that still look like usage.
    pub unknown_usage_lines: u64,
    /// Rollouts that could not be read although they were not brand new
    /// (I/O error, corrupt archive).
    pub unreadable_files: u64,
    /// The usage rows stopped and a long `token_count` run took over.
    pub regime_flips: u64,
    // Informational, never suspicious on their own.
    pub copied_history_files: u64,
    pub copied_history_rows: u64,
    pub chain_drops: u64,
    pub twins_only_tail: u64,
}

impl CodexDrift {
    pub fn suspicious(&self) -> bool {
        self.malformed_usage_lines > 0
            || self.unknown_usage_lines > 0
            || self.unreadable_files > 0
            || self.regime_flips > 0
    }

    pub fn absorb(&mut self, other: &CodexDrift) {
        self.malformed_usage_lines += other.malformed_usage_lines;
        self.unknown_usage_lines += other.unknown_usage_lines;
        self.unreadable_files += other.unreadable_files;
        self.regime_flips += other.regime_flips;
        self.copied_history_files += other.copied_history_files;
        self.copied_history_rows += other.copied_history_rows;
        self.chain_drops += other.chain_drops;
        self.twins_only_tail += other.twins_only_tail;
    }
}

/// Cross-file identity of what has already been counted in this pass. A read
/// CONSULTS the pass-wide set and records what it adds separately; the
/// additions are merged only once the read succeeded, so a read that fails
/// part-way leaves no keys behind.
#[derive(Debug, Default)]
pub(crate) struct CodexDedup {
    /// `response_id` of counted usage rows.
    usage: BTreeSet<u64>,
    /// (timestamp, cumulative) of counted chain events.
    chain: BTreeSet<u64>,
}

impl CodexDedup {
    /// Fold in the keys of a read that succeeded. Reads run against scratch
    /// bookkeeping and only merge once they produced a result.
    fn merge(&mut self, other: CodexDedup) {
        self.usage.extend(other.usage);
        self.chain.extend(other.chain);
    }
}

fn codex_hash(parts: &[&str]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for part in parts {
        part.hash(&mut h);
    }
    h.finish()
}

pub(crate) struct CodexIngest {
    pub records: Vec<UsageRecord>,
    /// Bytes of (decompressed) content consumed through the last complete
    /// line — NOT the file size observed afterwards: a rollout that grows
    /// while it is being read must not have the growth skipped forever.
    pub scan_offset: u64,
    pub resume: CodexResume,
    /// Last cumulative snapshot of the region, for the next tail read.
    pub anchor: Option<CachedAnchor>,
}

enum Held {
    Chain(CodexTokenEvent),
    Usage(UsageRecord, u64),
}

/// First time this usage row is seen in the pass?
fn first_usage_row(known: &CodexDedup, added: &mut CodexDedup, key: u64) -> bool {
    !known.usage.contains(&key) && added.usage.insert(key)
}

/// The usage rows of a region. A row is PRESENT whether or not it is new to
/// this pass: a verbatim copy whose rows were all counted elsewhere is still
/// usage-era content, and its `token_count` twins are still twins.
struct UsageRows<'a> {
    known: &'a CodexDedup,
    added: &'a mut CodexDedup,
    /// Rows new to this pass — what this read emits.
    emitted: Vec<UsageRecord>,
    /// Rows present in the region, counted before or not.
    present: usize,
    first: Option<UsageRecord>,
    last: Option<(i64, i64)>,
}

/// What the usage rows of a region came to.
struct UsageOfRegion {
    /// Rows new to this pass — what this read emits.
    emitted: Vec<UsageRecord>,
    /// Rows present in the region, counted before or not.
    present: usize,
    first: Option<UsageRecord>,
    last: Option<(i64, i64)>,
}

impl<'a> UsageRows<'a> {
    fn new(known: &'a CodexDedup, added: &'a mut CodexDedup) -> Self {
        UsageRows {
            known,
            added,
            emitted: Vec::new(),
            present: 0,
            first: None,
            last: None,
        }
    }

    fn push(&mut self, record: UsageRecord, key: u64) {
        self.present += 1;
        if self.first.is_none() {
            self.first = Some(record.clone());
        }
        self.last = Some((record.usage.input_tokens, record.usage.output_tokens));
        if first_usage_row(self.known, self.added, key) {
            self.emitted.push(record);
        }
    }

    /// Release the bookkeeping borrows.
    fn finish(self) -> UsageOfRegion {
        UsageOfRegion {
            emitted: self.emitted,
            present: self.present,
            first: self.first,
            last: self.last,
        }
    }
}

fn release(held: &mut Vec<Held>, events: &mut Vec<CodexTokenEvent>, rows: &mut UsageRows<'_>) {
    for row in held.drain(..) {
        match row {
            Held::Chain(e) => events.push(e),
            Held::Usage(r, key) => rows.push(r, key),
        }
    }
}

fn line_epoch(obj: &serde_json::Value) -> Option<f64> {
    obj.get("timestamp")
        .and_then(|v| v.as_str())
        .and_then(parse_iso)
        .map(|dt| dt.timestamp() as f64)
}

fn chain_epoch(event: &CodexTokenEvent) -> Option<f64> {
    event
        .timestamp
        .as_deref()
        .and_then(parse_iso)
        .map(|dt| dt.timestamp() as f64)
}

/// THE ingest engine: turn the lines of one rollout region into records.
///
/// `resume` is `None` for a full read from byte 0 and `Some` for a tail read
/// that continues a previous one from `base_offset`. `known` is what the
/// pass has counted so far (read-only); what this read adds is collected in
/// `added` for the caller to merge once it succeeded. Every caller of Codex
/// data goes through here.
pub(crate) fn codex_ingest<R: std::io::BufRead + ?Sized>(
    reader: &mut R,
    base_offset: u64,
    resume: Option<&CodexResume>,
    fallback_day: &str,
    known: &CodexDedup,
    added: &mut CodexDedup,
    drift: &mut CodexDrift,
) -> std::io::Result<CodexIngest> {
    let resumed = resume.is_some();
    let mut st = resume.cloned().unwrap_or_default();
    if st.model.is_empty() {
        st.model = "unknown".to_string();
    }
    let mut events: Vec<CodexTokenEvent> = Vec::new();
    let mut rows = UsageRows::new(known, added);
    // Leading rows are held until it is known whether the rollout opens with
    // a copied-history burst.
    let mut held: Vec<Held> = Vec::new();
    let mut held_ids: BTreeSet<u64> = BTreeSet::new();
    let mut burst_decided = resumed;
    let mut copied_rows = 0u64;
    let mut first_chain_offset: Option<u64> = None;
    let mut consumed = base_offset;
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);

    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let complete = buf.last() == Some(&b'\n');
        let line_offset = consumed;
        let kind = codex_line_kind(&buf);
        if kind == CodexLine::Other {
            if !complete {
                break; // last line is still being written
            }
            consumed += n as u64;
            continue;
        }
        let obj: serde_json::Value = match serde_json::from_slice(&buf) {
            Ok(obj) => obj,
            Err(_) => {
                if !complete {
                    break; // last line is still being written
                }
                consumed += n as u64;
                if matches!(kind, CodexLine::Usage | CodexLine::Chain) {
                    drift.malformed_usage_lines += 1;
                }
                continue;
            }
        };
        consumed += n as u64;
        match kind {
            CodexLine::Meta => {
                if !resumed {
                    if st.session_id.is_empty() {
                        if let Some(id) = obj
                            .pointer("/payload/id")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            st.session_id = id.to_string();
                        }
                    }
                    if st.created_at.is_none() {
                        st.created_at = line_epoch(&obj);
                    }
                }
            }
            CodexLine::Model => {
                if let Some(m) = obj
                    .pointer("/payload/model")
                    .and_then(|v| v.as_str())
                    .filter(|m| !m.is_empty())
                {
                    st.model = model_key(m);
                }
            }
            CodexLine::MaybeUsage => drift.unknown_usage_lines += 1,
            CodexLine::Usage | CodexLine::Chain => {
                let (row, id): (Option<Held>, Option<u64>) = if kind == CodexLine::Usage {
                    let key = codex_usage_key(&obj);
                    match codex_usage_record(&obj, &st.model, fallback_day) {
                        Some(rec) => (Some(Held::Usage(rec, key)), Some(key)),
                        None => {
                            drift.malformed_usage_lines += 1;
                            (None, None)
                        }
                    }
                } else {
                    if first_chain_offset.is_none() {
                        first_chain_offset = Some(line_offset);
                    }
                    match codex_chain_event(&obj, &st.model) {
                        Some(ev) => {
                            let id = ev
                                .cumulative
                                .as_ref()
                                .filter(|c| c.total_tokens > 0)
                                .map(|c| c.total_tokens as u64);
                            (Some(Held::Chain(ev)), id)
                        }
                        None => (None, None),
                    }
                };
                let Some(row) = row else {
                    continue;
                };
                if let Some(ts) = line_epoch(&obj) {
                    if let Some(prev) = st.copy_burst_ts {
                        if ts - prev <= CODEX_COPY_MAX_GAP_SECS {
                            st.copy_burst_ts = Some(ts);
                            copied_rows += 1;
                            continue;
                        }
                        st.copy_burst_ts = None; // the burst ended before this row
                    } else if !burst_decided {
                        if st
                            .created_at
                            .is_some_and(|c| ts - c < CODEX_COPY_DETECT_WINDOW_SECS)
                        {
                            held.push(row);
                            held_ids.extend(id);
                            if held_ids.len() >= 2 {
                                // A fork: the parent's history, re-stamped here.
                                st.copy_burst_ts = Some(ts);
                                burst_decided = true;
                                copied_rows += held.len() as u64;
                                held.clear();
                            }
                            continue;
                        }
                        burst_decided = true;
                    }
                } else if !burst_decided {
                    burst_decided = true;
                }
                release(&mut held, &mut events, &mut rows);
                match row {
                    Held::Chain(e) => events.push(e),
                    Held::Usage(r, key) => rows.push(r, key),
                }
            }
            CodexLine::Other => {}
        }
    }
    release(&mut held, &mut events, &mut rows);
    let usage_of_region = rows.finish();
    let usage = usage_of_region.emitted;
    if copied_rows > 0 {
        drift.copied_history_files += 1;
        drift.copied_history_rows += copied_rows;
    }

    // Which chain events are NOT covered by a usage row.
    let tur_era_before = resumed && resume.is_some_and(|r| r.tur_era);
    let in_usage_era = usage_of_region.present > 0;
    let first_usage_ts = usage_of_region
        .first
        .as_ref()
        .and_then(|r| r.timestamp.as_deref())
        .and_then(parse_iso)
        .map(|dt| dt.timestamp() as f64);
    let mut chain_from = 0usize;
    let mut chain_len = 0usize;
    let mut hold_back = false;
    if in_usage_era {
        if !tur_era_before {
            // Entering the usage era: the chain covers the earlier
            // (pre-upgrade) requests only.
            chain_len = events
                .iter()
                .take_while(|e| {
                    chain_epoch(e)
                        .zip(first_usage_ts)
                        .is_some_and(|(t, f)| t < f)
                })
                .count();
            if let Some(first) = usage_of_region.first.as_ref() {
                if chain_len > 0 && is_boundary_twin(&events[chain_len - 1], first, first_usage_ts)
                {
                    chain_len -= 1;
                }
            }
        }
    } else if !tur_era_before {
        chain_len = events.len(); // old-format content
    } else if events.is_empty() {
        // Nothing usage-bearing in this tail.
    } else if events.len() >= CODEX_REGIME_FLIP_MIN_TC {
        // The usage rows stopped: the chain takes over again. A leading
        // event that is the twin of the last usage row counted by an
        // earlier read is not usage.
        chain_len = events.len();
        drift.regime_flips += 1;
        if resume.and_then(|r| r.previous.as_ref()).is_none() {
            if let Some((input, output)) = resume.and_then(|r| r.last_usage) {
                while chain_from < events.len()
                    && events[chain_from]
                        .last
                        .as_ref()
                        .is_some_and(|l| l.input_tokens == input && l.output_tokens == output)
                {
                    chain_from += 1;
                }
            }
        }
    } else {
        // `token_count` twins of usage rows an earlier read already counted.
        // Too few to be a format change, so emit nothing — and do not step
        // past them: if more keep arriving without any usage row, the next
        // read sees the whole run and flips. Nothing is ever lost.
        drift.twins_only_tail += events.len() as u64;
        hold_back = true;
    }
    let mut records = codex_chain_records(
        &st.session_id,
        &events[chain_from..chain_len],
        resume.and_then(|r| r.previous.as_ref()),
        &known.chain,
        &mut added.chain,
        drift,
    );
    records.extend(usage.iter().cloned());
    st.last_usage = usage_of_region.last.or(st.last_usage);
    if records.iter().any(|r| r.model == "unknown") {
        if let Some(opening) = records
            .iter()
            .find(|r| r.model != "unknown")
            .map(|r| r.model.clone())
        {
            for r in records.iter_mut() {
                if r.model == "unknown" {
                    r.model = opening.clone();
                }
            }
        }
    }
    let anchor = if hold_back {
        None
    } else {
        events.iter().rev().find_map(|e| {
            let u = e.cumulative.as_ref()?;
            if u.total_tokens <= 0 {
                return None;
            }
            Some(CachedAnchor::from_usage(chain_epoch(e)?, u))
        })
    };
    st.tur_era = tur_era_before || in_usage_era;
    let scan_offset = if hold_back {
        first_chain_offset.unwrap_or(consumed)
    } else {
        consumed
    };
    Ok(CodexIngest {
        records,
        scan_offset,
        resume: st,
        anchor,
    })
}

fn is_boundary_twin(event: &CodexTokenEvent, first: &UsageRecord, first_ts: Option<f64>) -> bool {
    let Some(last) = event.last.as_ref() else {
        return false;
    };
    if last.input_tokens != first.usage.input_tokens
        || last.output_tokens != first.usage.output_tokens
    {
        return false;
    }
    chain_epoch(event)
        .zip(first_ts)
        .is_some_and(|(a, b)| (a - b).abs() <= CODEX_TWIN_WINDOW_SECS)
}

// ---------------------------------------------------------------------------
// Line classification and per-row records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexLine {
    Other,
    Meta,
    Model,
    Usage,
    Chain,
    /// Unknown line type that still looks like usage.
    MaybeUsage,
}

const TYPE_MARKER: &[u8] = b"\"type\":\"";

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Classify one rollout line from its top-level `"type"`, looking only at the
/// head of the line first (every rollout line puts its type there), so the
/// gigabytes of other content are never parsed.
fn codex_line_kind(buf: &[u8]) -> CodexLine {
    let at = match find(&buf[..buf.len().min(256)], TYPE_MARKER) {
        Some(at) => at,
        None => match find(buf, TYPE_MARKER) {
            Some(at) => at,
            // Not a typed line — unless it mentions usage, in which case the
            // layout changed under us.
            None => {
                return if find(buf, b"token_usage_record").is_some()
                    || find(buf, b"token_count").is_some()
                {
                    CodexLine::MaybeUsage
                } else {
                    CodexLine::Other
                };
            }
        },
    };
    let rest = &buf[at + TYPE_MARKER.len()..];
    if rest.starts_with(b"session_meta\"") {
        return CodexLine::Meta;
    }
    if rest.starts_with(b"turn_context\"") {
        return CodexLine::Model;
    }
    if rest.starts_with(b"token_usage_record\"") {
        return CodexLine::Usage;
    }
    if rest.starts_with(b"event_msg\"") {
        let tail = &rest[b"event_msg\"".len()..];
        return if find(&tail[..tail.len().min(512)], b"\"type\":\"token_count\"").is_some() {
            CodexLine::Chain
        } else {
            CodexLine::Other
        };
    }
    let type_word = &rest[..rest.iter().position(|&b| b == b'"').unwrap_or(rest.len())];
    let looks_like_usage =
        find(type_word, b"token").is_some() || find(type_word, b"usage").is_some();
    if looks_like_usage {
        CodexLine::MaybeUsage
    } else {
        CodexLine::Other
    }
}

/// Official-dashboard display total for Codex: the usage page counts each
/// cached-input token as 4/3. This was fitted on two days of the user's
/// official numbers (11-17/11-18); three other days did not fit. The engine
/// only guarantees "one record per request, exactly what the rollout
/// reports" — the display total is this one conversion on top.
fn codex_official_total(u: &TokenUsageCounts) -> i64 {
    u.input_tokens + u.output_tokens + u.cache_read_input_tokens / 3
}

/// One `token_usage_record` line → one record (absolute per-request usage).
fn codex_usage_record(
    obj: &serde_json::Value,
    model: &str,
    fallback_day: &str,
) -> Option<UsageRecord> {
    let u = obj.pointer("/payload/usage")?;
    let field = |k: &str| u.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
    let (input, cached, cache_w, output, reasoning, total) = (
        field("input_tokens"),
        field("cached_input_tokens"),
        field("cache_write_input_tokens"),
        field("output_tokens"),
        field("reasoning_output_tokens"),
        field("total_tokens"),
    );
    if input <= 0 && output <= 0 && total <= 0 {
        return None;
    }
    // input INCLUDES the cached tokens (total == input + output on real rows).
    let mut usage = crate::agent_sources::canonical_counts(
        input,
        output,
        cached,
        cache_w,
        reasoning,
        true,
        Some(total.max(input + output)),
    );
    usage.total_tokens = codex_official_total(&usage);
    let (date, ts) = match obj
        .get("timestamp")
        .and_then(|v| v.as_str())
        .and_then(parse_iso)
    {
        Some(dt) => (
            day_string_from_epoch(dt.timestamp() as f64),
            Some(iso_string_from_epoch(dt.timestamp() as f64)),
        ),
        None => (fallback_day.to_string(), None),
    };
    Some(UsageRecord {
        date,
        timestamp: ts,
        tool: "Codex".to_string(),
        model: model.to_string(),
        usage,
        cost_usd: None,
    })
}

/// Identity of a usage row: its `response_id`, or the row's own numbers when
/// a row has none.
fn codex_usage_key(obj: &serde_json::Value) -> u64 {
    if let Some(rid) = obj
        .pointer("/payload/response_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return codex_hash(&["rid", rid]);
    }
    let num = |k: &str| {
        obj.pointer("/payload/usage")
            .and_then(|u| u.get(k))
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .to_string()
    };
    codex_hash(&[
        "row",
        obj.get("timestamp").and_then(|v| v.as_str()).unwrap_or(""),
        &num("input_tokens"),
        &num("cached_input_tokens"),
        &num("output_tokens"),
    ])
}

/// One `event_msg/token_count` line → one chain event.
fn codex_chain_event(obj: &serde_json::Value, model: &str) -> Option<CodexTokenEvent> {
    let timestamp = obj
        .get("timestamp")
        .and_then(|v| v.as_str())
        .map(String::from)?;
    let info = obj.pointer("/payload/info");
    let cumulative = info
        .and_then(|i| i.get("total_token_usage"))
        .map(|v| normalize_usage(Some(v)));
    let last = info
        .and_then(|i| i.get("last_token_usage"))
        .map(|v| normalize_usage(Some(v)));
    if cumulative.is_none() && last.is_none() {
        return None;
    }
    Some(CodexTokenEvent {
        timestamp: Some(timestamp),
        model: model.to_string(),
        cumulative,
        last,
        model_context_window: info
            .and_then(|i| i.get("model_context_window"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0),
    })
}

// ---------------------------------------------------------------------------
// Chain arithmetic (only where no usage row covers the request)
// ---------------------------------------------------------------------------

/// One `token_count` event from a Codex rollout, holding both usage flavors.
#[derive(Debug, Clone)]
struct CodexTokenEvent {
    timestamp: Option<String>,
    model: String,
    /// `info.total_token_usage` — session-cumulative.
    cumulative: Option<TokenUsageCounts>,
    /// `info.last_token_usage` — last turn's snapshot.
    last: Option<TokenUsageCounts>,
    /// `info.model_context_window` — used to recognize sentinel values.
    model_context_window: i64,
}

/// Upstream `isCodexBreakdownConsistent`: all parts non-negative, input+output
/// equals total, cache contained in input, reasoning contained in output.
fn codex_breakdown_consistent(u: &TokenUsageCounts, total: i64) -> bool {
    u.input_tokens >= 0
        && u.output_tokens >= 0
        && u.cache_creation_input_tokens >= 0
        && u.cache_read_input_tokens >= 0
        && u.reasoning_output_tokens >= 0
        && u.input_tokens + u.output_tokens == total
        && u.cache_creation_input_tokens + u.cache_read_input_tokens <= u.input_tokens
        && u.reasoning_output_tokens <= u.output_tokens
}

/// Upstream `isCodexContextWindowSentinel`: an all-zero cumulative whose total
/// equals the model context window is a synthetic marker, not usage.
fn codex_is_context_window_sentinel(event: &CodexTokenEvent) -> bool {
    let Some(c) = event.cumulative.as_ref() else {
        return false;
    };
    c.input_tokens == 0
        && c.output_tokens == 0
        && c.cache_creation_input_tokens == 0
        && c.cache_read_input_tokens == 0
        && c.reasoning_output_tokens == 0
        && event.last.as_ref().map(|l| l.total_tokens).unwrap_or(0) == 0
        && event.model_context_window > 0
        && c.total_tokens == event.model_context_window
}

/// Upstream `codexIncrementUsage`: distribute a delta total across fields.
/// Prefers the `last` snapshot when it exactly matches the delta; else the
/// per-field difference (when monotonic); else a total-only record.
fn codex_increment_usage(
    current: &TokenUsageCounts,
    previous: Option<&TokenUsageCounts>,
    last: Option<&TokenUsageCounts>,
    total: i64,
) -> TokenUsageCounts {
    if let Some(last) = last {
        if last.total_tokens == total && codex_breakdown_consistent(last, total) {
            let mut result = last.clone();
            result.total_tokens = total;
            return result;
        }
    }
    let empty = TokenUsageCounts::default();
    let prev = previous.unwrap_or(&empty);
    let monotonic = current.input_tokens >= prev.input_tokens
        && current.output_tokens >= prev.output_tokens
        && current.cache_creation_input_tokens >= prev.cache_creation_input_tokens
        && current.cache_read_input_tokens >= prev.cache_read_input_tokens
        && current.reasoning_output_tokens >= prev.reasoning_output_tokens;
    if monotonic {
        let result = TokenUsageCounts {
            input_tokens: current.input_tokens - prev.input_tokens,
            output_tokens: current.output_tokens - prev.output_tokens,
            cache_creation_input_tokens: current.cache_creation_input_tokens
                - prev.cache_creation_input_tokens,
            cache_read_input_tokens: current.cache_read_input_tokens - prev.cache_read_input_tokens,
            reasoning_output_tokens: current.reasoning_output_tokens - prev.reasoning_output_tokens,
            total_tokens: total,
        };
        if codex_breakdown_consistent(&result, total) {
            return result;
        }
    }
    TokenUsageCounts {
        total_tokens: total,
        ..Default::default()
    }
}

/// Turn the UNCOVERED `token_count` events of a region into records: one per
/// increment of the cumulative counter, continuing from `initial_previous`
/// (the last snapshot of the previous region, if any). Rollouts without the
/// cumulative schema fall back to the per-event `last` estimate. `known` is
/// what the pass counted already; new keys go to `added`.
fn codex_chain_records(
    session_id: &str,
    events: &[CodexTokenEvent],
    initial_previous: Option<&TokenUsageCounts>,
    known: &BTreeSet<u64>,
    added: &mut BTreeSet<u64>,
    drift: &mut CodexDrift,
) -> Vec<UsageRecord> {
    let mut records: Vec<UsageRecord> = Vec::new();
    let has_cumulative_schema = events.iter().any(|e| e.cumulative.is_some());

    if !has_cumulative_schema {
        for event in events {
            let Some(usage) = event.last.as_ref() else {
                continue;
            };
            if usage.total_tokens <= 0 {
                continue;
            }
            let Some(timestamp) = event.timestamp.as_ref() else {
                continue;
            };
            let Some(day) = day_string_from_iso(timestamp) else {
                continue;
            };
            let key = codex_hash(&[
                "legacy",
                session_id,
                timestamp,
                &usage.total_tokens.to_string(),
            ]);
            if known.contains(&key) || !added.insert(key) {
                continue;
            }
            let mut usage = usage.clone();
            usage.finalize_total();
            usage.total_tokens = codex_official_total(&usage);
            records.push(UsageRecord {
                date: day,
                timestamp: Some(timestamp.clone()),
                tool: "Codex".to_string(),
                model: event.model.clone(),
                usage,
                cost_usd: None,
            });
        }
        return records;
    }

    // Cumulative schema: per-event usage = delta between consecutive totals.
    let mut previous: Option<TokenUsageCounts> = initial_previous.cloned();
    for event in events {
        let Some(current) = event.cumulative.as_ref() else {
            continue;
        };
        if current.total_tokens <= 0 {
            continue;
        }
        let Some(timestamp) = event.timestamp.as_ref() else {
            continue;
        };
        let Some(day) = day_string_from_iso(timestamp) else {
            continue;
        };

        let delta_total: i64;
        match previous.as_ref() {
            Some(prev) => {
                if current.total_tokens == prev.total_tokens {
                    continue; // duplicate snapshot of the same request
                } else if current.total_tokens > prev.total_tokens {
                    delta_total = current.total_tokens - prev.total_tokens;
                } else if codex_is_context_window_sentinel(event) {
                    continue;
                } else {
                    // The counter went down. Counting the drop as a restart
                    // would re-count a resumed history several times over
                    // (measured on live files); the counter was never seen to
                    // decrease across compactions. Skip and keep the maximum.
                    drift.chain_drops += 1;
                    continue;
                }
            }
            None => {
                // First snapshot of the chain. When it is far larger than the
                // turn's own usage it continues a history this file does not
                // contain (resume); count this turn only.
                let last_total = event.last.as_ref().map(|l| l.total_tokens).unwrap_or(0);
                if last_total > 0 {
                    delta_total = last_total;
                } else {
                    previous = Some(current.clone());
                    continue;
                }
            }
        }
        if delta_total <= 0 {
            continue;
        }
        let mut usage =
            codex_increment_usage(current, previous.as_ref(), event.last.as_ref(), delta_total);
        usage.total_tokens = codex_official_total(&usage);
        // Cross-file identity of a chain event. Two independent sessions can
        // reach the same cumulative value (measured: 18 such pairs on one
        // day) — only the timestamp tells a verbatim copy from a coincidence.
        let key = codex_hash(&["cumulative", timestamp, &current.total_tokens.to_string()]);
        if known.contains(&key) || !added.insert(key) {
            previous = Some(current.clone());
            continue;
        }
        records.push(UsageRecord {
            date: day,
            timestamp: Some(timestamp.clone()),
            tool: "Codex".to_string(),
            model: event.model.clone(),
            usage,
            cost_usd: None,
        });
        previous = Some(current.clone());
    }
    records
}

// ---------------------------------------------------------------------------
// Reading one rollout
// ---------------------------------------------------------------------------

fn fallback_session_from_path(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Opens a rollout for reading from `start` bytes of its (decompressed)
/// content. `.jsonl.zst` archives are decoded on the fly; zstd streams are
/// not seekable, so a start offset is skipped by decoding up to it.
fn open_rollout(path: &Path, start: u64) -> Option<Box<dyn std::io::BufRead>> {
    let file = fs::File::open(path).ok()?;
    let is_zst = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".jsonl.zst"));
    if !is_zst {
        use std::io::{Seek, SeekFrom};
        let mut file = file;
        if start > 0 {
            file.seek(SeekFrom::Start(start)).ok()?;
        }
        return Some(Box::new(std::io::BufReader::with_capacity(1 << 20, file)));
    }
    use std::io::Read;
    let source = std::io::BufReader::with_capacity(256 * 1024, file);
    let decoder = ruzstd::decoding::StreamingDecoder::new(source).ok()?;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, decoder);
    if start > 0 {
        let mut skip = (&mut reader).take(start);
        let skipped = std::io::copy(&mut skip, &mut std::io::sink()).ok()?;
        if skipped != start {
            return None;
        }
    }
    Some(Box::new(reader))
}

/// Decompressed length declared in a zstd frame header, when it declares
/// one. Codex archives always do.
fn zstd_frame_content_size(head: &[u8]) -> Option<u64> {
    const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
    const DICT_ID_LEN: [usize; 4] = [0, 1, 2, 4];
    if head.len() < 5 || head[..4] != MAGIC {
        return None;
    }
    let descriptor = head[4];
    let single_segment = descriptor & 0x20 != 0;
    // magic | descriptor | [window] | [dictionary id] | [content size]
    let start = 5 + usize::from(!single_segment) + DICT_ID_LEN[(descriptor & 0x03) as usize];
    let len = match (descriptor >> 6, single_segment) {
        (0, true) => 1,
        (1, _) => 2,
        (2, _) => 4,
        (3, _) => 8,
        _ => return None, // content size not declared
    };
    let bytes = head.get(start..start + len)?;
    let mut value = 0u64;
    for (i, byte) in bytes.iter().enumerate() {
        value |= u64::from(*byte) << (8 * i);
    }
    // A 2-byte field carries the value minus 256.
    Some(value + if len == 2 { 256 } else { 0 })
}

fn rollout_content_size(path: &Path) -> Option<u64> {
    use std::io::Read;
    let mut head = [0u8; 18];
    let mut file = fs::File::open(path).ok()?;
    let n = file.read(&mut head).ok()?;
    zstd_frame_content_size(&head[..n])
}

fn is_zst(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".jsonl.zst"))
}

/// Read the part of a rollout appended since `st.scan_offset` and continue
/// its entry. Bookkeeping is scratch: a read that fails part-way must leave
/// no keys behind, or the retry's identical rows would look like duplicates.
fn codex_tail_op(
    path: &Path,
    key: &str,
    st: &CodexFileState,
    dedup: &mut CodexDedup,
    drift: &mut CodexDrift,
) -> Option<CodexOp> {
    let (size, mtime) = file_meta(path)?;
    let mut reader = open_rollout(path, st.scan_offset)?;
    let fallback_day = day_string_from_epoch(mtime);
    let (mut added, mut scratch_drift) = (CodexDedup::default(), CodexDrift::default());
    let r = codex_ingest(
        &mut *reader,
        st.scan_offset,
        Some(&st.resume),
        &fallback_day,
        dedup,
        &mut added,
        &mut scratch_drift,
    )
    .ok()?;
    dedup.merge(added);
    drift.absorb(&scratch_drift);
    Some(CodexOp::Append {
        key: key.to_string(),
        base_offset: st.scan_offset,
        records: r.records,
        anchor: r.anchor,
        tur_era: r.resume.tur_era,
        scan_offset: r.scan_offset,
        size,
        mtime,
    })
}

/// Read one rollout and produce the operation that brings its cache entry up
/// to date. Every caller goes through here, so a first read, a re-read after
/// a rules change and a tail read all produce the same records.
pub(crate) fn codex_read_file(
    path: &Path,
    key: &str,
    state: Option<&CodexFileState>,
    dedup: &mut CodexDedup,
    drift: &mut CodexDrift,
) -> Option<CodexOp> {
    let (size, mtime) = file_meta(path)?;
    if let Some(st) = state.filter(|s| s.model_rev == Some(CODEX_MODEL_REV)) {
        let stamp_unchanged = st.size == size && (st.mtime - mtime).abs() < 0.001;
        // The second case is a tail held back pending more lines: nothing new
        // to read, only the stamp moved.
        if stamp_unchanged || (st.scan_offset > 0 && st.scan_offset == size) {
            return Some(CodexOp::Touch {
                key: key.to_string(),
                size,
                mtime,
            });
        }
        if st.scan_offset > 0 && size > st.scan_offset {
            if let Some(op) = codex_tail_op(path, key, st, dedup, drift) {
                return Some(op);
            } // unreadable tail: fall through to a full read
        }
    }
    let fallback_day = day_string_from_epoch(mtime);
    // A rollout that fails to read is only worth a warning once it is not
    // brand new: being written right now is not a fault.
    let mut unreadable = || {
        if std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
            - mtime
            > 120.0
        {
            drift.unreadable_files += 1;
        }
    };
    let Some(mut reader) = open_rollout(path, 0) else {
        unreadable();
        return None;
    };
    let (mut added, mut scratch_drift) = (CodexDedup::default(), CodexDrift::default());
    let ingest = match codex_ingest(
        &mut *reader,
        0,
        None,
        &fallback_day,
        dedup,
        &mut added,
        &mut scratch_drift,
    ) {
        Ok(ingest) => ingest,
        Err(_) => {
            unreadable();
            return None;
        }
    };
    if ingest.resume.copy_burst_ts.is_some() {
        // Still inside a copied-history burst: the fork's history is being
        // written right now. Not cached — the next pass reads it whole.
        return None;
    }
    if is_zst(path) {
        // A sealed archive is only cached once it is complete.
        if let Some(content) = rollout_content_size(path) {
            if content != ingest.scan_offset {
                return None;
            }
        }
    }
    dedup.merge(added);
    drift.absorb(&scratch_drift);
    // The file may have grown while it was read: stamp what was read.
    let (size, mtime) = file_meta(path).unwrap_or((size, mtime));
    let session_id = if ingest.resume.session_id.is_empty() {
        fallback_session_from_path(path)
    } else {
        ingest.resume.session_id.clone()
    };
    Some(CodexOp::Replace {
        key: key.to_string(),
        entry: CachedUsageFile {
            tool: "Codex".to_string(),
            size,
            mtime,
            records: ingest.records.iter().map(CachedRecord::from).collect(),
            codex_session: Some(session_id),
            codex_parent_session: None,
            codex_created_at: ingest.resume.created_at,
            codex_anchors: ingest.anchor.into_iter().collect(),
            scan_offset: ingest.scan_offset,
            cursor_est_rev: None,
            model_rev: Some(CODEX_MODEL_REV),
            codex_tur_era: ingest.resume.tur_era,
        },
    })
}

// ---------------------------------------------------------------------------
// Applying a read to the shared cache
// ---------------------------------------------------------------------------

/// A change to one cache entry, reported by a read and applied to the shared
/// cache by the thread that owns it.
#[derive(Debug)]
pub(crate) enum CodexOp {
    /// The whole rollout was read: its entry is replaced.
    Replace { key: String, entry: CachedUsageFile },
    /// The rollout grew: these records continue the entry that is still at
    /// `base_offset`. Anything else means a newer read got there first.
    Append {
        key: String,
        base_offset: u64,
        records: Vec<UsageRecord>,
        anchor: Option<CachedAnchor>,
        tur_era: bool,
        scan_offset: u64,
        size: u64,
        mtime: f64,
    },
    /// Unchanged content; refresh the freshness stamp only.
    Touch { key: String, size: u64, mtime: f64 },
    /// The rollout this entry was read from is gone (replaced by its
    /// compressed form, which now has an entry of its own).
    Retire { key: String },
    /// The rollout was compressed: its entry moves from the `.jsonl` key to
    /// the `.jsonl.zst` key (same content), optionally followed by a tail.
    Migrate {
        legacy_key: String,
        key: String,
        size: u64,
        mtime: f64,
        append: Option<Box<CodexOp>>,
    },
}

/// Apply reported changes. Returns how many took effect; ones that no longer
/// match the cache (a newer read already advanced the entry) are dropped.
pub(crate) fn codex_apply(cache: &mut CollectorCache, ops: Vec<CodexOp>) -> usize {
    let mut applied = 0;
    for op in ops {
        if codex_apply_one(cache, op) {
            applied += 1;
        }
    }
    applied
}

fn codex_apply_one(cache: &mut CollectorCache, op: CodexOp) -> bool {
    match op {
        CodexOp::Replace { key, entry } => {
            // A full read that got further may already be cached (the
            // synchronous path finished later): keep the one that read more.
            if let Some(current) = cache.files.get(&key) {
                if current.tool == "Codex"
                    && current.model_rev == entry.model_rev
                    && current.scan_offset > entry.scan_offset
                {
                    return false;
                }
            }
            cache.files.insert(key, entry);
            true
        }
        CodexOp::Append {
            key,
            base_offset,
            records,
            anchor,
            tur_era,
            scan_offset,
            size,
            mtime,
        } => {
            let Some(entry) = cache.files.get_mut(&key) else {
                return false;
            };
            if entry.tool != "Codex"
                || entry.model_rev != Some(CODEX_MODEL_REV)
                || entry.scan_offset != base_offset
            {
                return false;
            }
            entry.records.extend(records.iter().map(CachedRecord::from));
            if let Some(anchor) = anchor {
                entry.codex_anchors = vec![anchor];
            }
            entry.codex_tur_era = tur_era;
            entry.scan_offset = scan_offset;
            entry.size = size;
            entry.mtime = mtime;
            true
        }
        CodexOp::Touch { key, size, mtime } => {
            let Some(entry) = cache.files.get_mut(&key) else {
                return false;
            };
            if entry.tool != "Codex" || entry.size != size {
                return false;
            }
            entry.mtime = mtime;
            true
        }
        CodexOp::Retire { key } => cache.files.remove(&key).is_some(),
        CodexOp::Migrate {
            legacy_key,
            key,
            size,
            mtime,
            append,
        } => {
            let Some(mut entry) = cache.files.remove(&legacy_key) else {
                return false;
            };
            if entry.tool != "Codex" {
                cache.files.insert(legacy_key, entry);
                return false;
            }
            entry.size = size;
            entry.mtime = mtime;
            cache.files.insert(key, entry);
            if let Some(append) = append {
                codex_apply_one(cache, *append);
            }
            true
        }
    }
}

// ---------------------------------------------------------------------------
// The background scan
// ---------------------------------------------------------------------------

/// Testability seam: production uses `Default` (real roots + the standard
/// budget); regression tests inject a fixture root and their own deadlines.
#[derive(Clone, Copy, Default)]
pub(crate) struct CodexScanScope<'a> {
    pub(crate) roots_override: Option<&'a [PathBuf]>,
    pub(crate) walk_deadline_override: Option<std::time::Instant>,
    pub(crate) parse_deadline_override: Option<std::time::Instant>,
}

pub(crate) struct CodexScanResult {
    /// The pass did not get through everything (walk or budget).
    pub timed_out: bool,
    pub live_paths: BTreeSet<String>,
    pub ops: Vec<CodexOp>,
    pub drift: CodexDrift,
}

fn codex_scan_diag_write(payload: serde_json::Value) {
    let path = paths::collector_cache_json()
        .parent()
        .map(|d| d.join("codex-scan-progress.json"));
    if let Some(path) = path {
        let _ = fs::write(&path, serde_json::to_string(&payload).unwrap_or_default());
    }
}

/// First day of the compressed-history horizon (local date).
fn codex_horizon() -> chrono::NaiveDate {
    Utc::now().with_timezone(&local_tz()).date_naive()
        - chrono::Days::new(CODEX_COMPRESSED_HISTORY_DAYS as u64)
}

/// `…/sessions/YYYY/MM/DD/<rollout>` → that date. Anything else counts as
/// recent (it is read rather than silently skipped).
fn codex_path_date(path: &Path) -> Option<chrono::NaiveDate> {
    let number = |dir: &Path| dir.file_name()?.to_str()?.parse::<u32>().ok();
    let day_dir = path.parent()?;
    let y = number(day_dir.parent()?.parent()?)?;
    let m = number(day_dir.parent()?)?;
    let d = number(day_dir)?;
    chrono::NaiveDate::from_ymd_opt(y as i32, m, d)
}

fn codex_in_horizon(path: &Path, horizon: chrono::NaiveDate) -> bool {
    codex_path_date(path).map_or(true, |date| date >= horizon)
}

/// One background pass: list every rollout, then bring the changed ones up to
/// date — live rollouts first (they carry the recent days), newest first
/// within each group. It reports only what changed and never touches the
/// shared cache itself.
pub(crate) fn codex_scan(
    states: &BTreeMap<String, CodexFileState>,
    scope: CodexScanScope<'_>,
) -> CodexScanResult {
    let scan_started = std::time::Instant::now();
    let budget = scope
        .parse_deadline_override
        .or(scope.walk_deadline_override)
        .unwrap_or_else(|| scan_started + CODEX_SCAN_BUDGET);
    let walk_budget = scope
        .walk_deadline_override
        .unwrap_or_else(|| scan_started + CODEX_SCAN_BUDGET);
    codex_scan_diag_write(serde_json::json!({ "phase": "walk_start", "elapsed_ms": 0 }));

    let roots: Vec<PathBuf> = scope
        .roots_override
        .map(|r| r.to_vec())
        .unwrap_or_else(paths::codex_jsonl_roots);
    let mut all_paths: Vec<PathBuf> = Vec::new();
    let mut walk_timed_out = false;
    for root in &roots {
        let (mut files, t) = jsonl_files_under_budget(root, walk_budget);
        walk_timed_out |= t;
        all_paths.append(&mut files);
    }
    all_paths.sort();
    all_paths.dedup();
    // Rollout names embed their creation time, so within each group a
    // descending name order is newest first.
    all_paths.sort_by_key(|p| {
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        std::cmp::Reverse((u8::from(name.ends_with(".jsonl.zst")), name))
    });

    let live_paths: BTreeSet<String> = all_paths
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    let mut result = CodexScanResult {
        timed_out: walk_timed_out,
        live_paths: live_paths.clone(),
        ops: Vec::new(),
        drift: CodexDrift::default(),
    };
    let mut dedup = CodexDedup::default();
    let horizon = codex_horizon();

    for (index, path) in all_paths.iter().enumerate() {
        if std::time::Instant::now() >= budget {
            result.timed_out = true;
            break;
        }
        if index % 25 == 0 {
            codex_scan_diag_write(serde_json::json!({
                "phase": "parse",
                "files_total": all_paths.len(),
                "file_index": index,
                "current": path.to_string_lossy(),
                "elapsed_ms": scan_started.elapsed().as_millis(),
            }));
        }
        let key = path.to_string_lossy().to_string();
        let state = states.get(&key);
        let mut retire_legacy: Option<String> = None;

        if is_zst(path) {
            // Sealed: an archive never changes, so a current entry is final
            // and costs nothing to keep — not even a stat.
            if state.is_some_and(|s| s.model_rev == Some(CODEX_MODEL_REV)) {
                continue;
            }
            // `x.jsonl.zst` is the rollout that used to be `x.jsonl`.
            let legacy_key = &key[..key.len() - ".zst".len()];
            let legacy = if live_paths.contains(legacy_key) {
                None
            } else {
                states.get(legacy_key)
            };
            if !codex_in_horizon(path, horizon) {
                // Too old to read for the first time. Keep what is known.
                if state.is_none() {
                    if let Some(old) = legacy {
                        result.ops.push(CodexOp::Migrate {
                            legacy_key: legacy_key.to_string(),
                            key,
                            size: old.size,
                            mtime: old.mtime,
                            append: None,
                        });
                    }
                }
                continue;
            }
            if let Some(old) = legacy {
                // The same rollout, compressed after it was parsed. Keep its
                // records and read only what was appended before compression.
                if old.model_rev == Some(CODEX_MODEL_REV) {
                    if let Some(append @ CodexOp::Append { .. }) =
                        codex_tail_op(path, &key, old, &mut dedup, &mut result.drift)
                    {
                        let nothing_new = matches!(
                            &append,
                            CodexOp::Append { scan_offset, base_offset, .. }
                                if scan_offset == base_offset
                        );
                        if let Some((size, mtime)) = file_meta(path) {
                            result.ops.push(CodexOp::Migrate {
                                legacy_key: legacy_key.to_string(),
                                key,
                                size,
                                mtime,
                                append: (!nothing_new).then_some(Box::new(append)),
                            });
                            continue;
                        }
                    }
                    // Shorter than what was parsed, or unreadable: read it whole.
                }
                retire_legacy = Some(legacy_key.to_string());
            }
        }

        if let Some(op) = codex_read_file(path, &key, state, &mut dedup, &mut result.drift) {
            result.ops.push(op);
            // Only once the archive has an entry of its own does the old key go.
            if let Some(legacy_key) = retire_legacy {
                result.ops.push(CodexOp::Retire { key: legacy_key });
            }
        }
    }

    codex_scan_diag_write(serde_json::json!({
        "phase": "done",
        "timed_out": result.timed_out,
        "files": all_paths.len(),
        "ops": result.ops.len(),
        "elapsed_ms": scan_started.elapsed().as_millis(),
        "drift": {
            "malformed_usage_lines": result.drift.malformed_usage_lines,
            "unknown_usage_lines": result.drift.unknown_usage_lines,
            "unreadable_files": result.drift.unreadable_files,
            "regime_flips": result.drift.regime_flips,
            "copied_history_files": result.drift.copied_history_files,
            "chain_drops": result.drift.chain_drops,
        },
    }));
    result
}

/// Fold a finished scan into the shared cache and return its drift.
pub(crate) fn codex_apply_result(
    cache: &mut CollectorCache,
    result: CodexScanResult,
) -> CodexDrift {
    let complete = !result.timed_out;
    let drift = result.drift.clone();
    let live = &result.live_paths;
    codex_apply(cache, result.ops);
    if complete {
        // Only a pass that got through the whole tree may prune: an
        // incomplete walk must never be mistaken for deleted files.
        let stale: Vec<String> = cache
            .files
            .iter()
            .filter(|(k, e)| e.tool == "Codex" && !live.contains(k.as_str()))
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale {
            cache.files.remove(&k);
        }
    }
    drift
}

// ---------------------------------------------------------------------------
// Recent activity (synchronous) and the per-pass entry point
// ---------------------------------------------------------------------------

/// The background scan and the synchronous recent path read the user's real
/// sessions tree; unit tests drive the engine through `codex_read_file` and
/// `codex_scan` on fixtures instead.
fn codex_background_enabled() -> bool {
    cfg!(not(test))
}

/// Bring recently modified live rollouts up to date on the calling thread, so
/// the last two days never wait for the background pass on a slow volume.
fn codex_refresh_recent(cache: &mut CollectorCache) {
    use chrono::Datelike;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let states = codex_states(cache);
    let mut candidates: Vec<String> = states
        .keys()
        .filter(|k| !k.ends_with(".jsonl.zst"))
        .cloned()
        .collect();
    // Plus rollouts created today or yesterday that are not cached yet.
    let today = Utc::now().with_timezone(&local_tz()).date_naive();
    for date in [today, today - chrono::Days::new(1)] {
        for root in paths::codex_jsonl_roots() {
            let dir = root
                .join(format!("{:04}", date.year()))
                .join(format!("{:02}", date.month()))
                .join(format!("{:02}", date.day()));
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if is_codex_rollout(&path) && !is_zst(&path) {
                    candidates.push(path.to_string_lossy().to_string());
                }
            }
        }
    }
    candidates.sort();
    candidates.dedup();
    let mut recent: Vec<(f64, u64, String)> = candidates
        .into_iter()
        .filter_map(|key| {
            let (size, mtime) = file_meta(Path::new(&key))?;
            (now - mtime <= CODEX_RECENT_WINDOW_SECS).then_some((mtime, size, key))
        })
        .collect();
    // Most recently active first, so the cap always keeps the live sessions.
    recent.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    let mut ops = Vec::new();
    let mut dedup = CodexDedup::default();
    let mut drift = CodexDrift::default();
    let mut full_bytes = 0u64;
    for (index, (_, size, key)) in recent.into_iter().enumerate() {
        if index >= CODEX_RECENT_MAX_FILES || full_bytes >= CODEX_RECENT_MAX_FULL_BYTES {
            break;
        }
        let state = states.get(&key);
        let resumable = state.is_some_and(|s| {
            s.model_rev == Some(CODEX_MODEL_REV) && s.scan_offset > 0 && s.scan_offset <= size
        });
        if resumable {
            if size - state.map_or(0, |s| s.scan_offset) > CODEX_RECENT_MAX_TAIL_BYTES {
                continue; // the background pass reads long tails
            }
        } else if size > CODEX_RECENT_MAX_FULL_BYTES - full_bytes {
            continue; // too big to read inside a refresh pass
        } else {
            full_bytes += size;
        }
        if let Some(op) = codex_read_file(Path::new(&key), &key, state, &mut dedup, &mut drift) {
            ops.push(op);
        }
    }
    codex_apply(cache, ops);
}

pub(crate) fn codex_cached_records(cache: &CollectorCache) -> (Vec<UsageRecord>, usize) {
    let mut records = Vec::new();
    let mut files = 0usize;
    for entry in cache.files.values().filter(|e| e.tool == "Codex") {
        files += 1;
        for c in &entry.records {
            records.push(UsageRecord {
                date: c.date.clone(),
                timestamp: c.timestamp.clone(),
                tool: c.tool.clone(),
                model: c.model.clone(),
                usage: c.usage.clone(),
                cost_usd: c.cost_usd,
            });
        }
    }
    (records, files)
}

/// Start a background scan unless one is genuinely already running. The scan
/// only receives the per-rollout state (small), never the records.
fn codex_spawn(cache: &CollectorCache) -> Option<std::sync::mpsc::Receiver<()>> {
    use std::sync::atomic::Ordering;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if CODEX_SCAN_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        let started = CODEX_SCAN_STARTED_MS.load(Ordering::SeqCst);
        if now_ms.saturating_sub(started) < CODEX_SCAN_STUCK_AFTER.as_millis() as u64 {
            return None; // a scan is running: one at a time
        }
        // Stuck on slow storage past any budget: take over from it.
    }
    let generation = CODEX_SCAN_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    CODEX_SCAN_STARTED_MS.store(now_ms, Ordering::SeqCst);
    let states = codex_states(cache);
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("codex-scan".into())
        .spawn(move || {
            // Releases the slot when the thread ends — panic included. A
            // takeover started a newer generation, which owns the slot then.
            struct InFlightGuard(u64);
            impl Drop for InFlightGuard {
                fn drop(&mut self) {
                    if CODEX_SCAN_GENERATION.load(Ordering::SeqCst) == self.0 {
                        CODEX_SCAN_IN_FLIGHT.store(false, Ordering::SeqCst);
                    }
                }
            }
            let _guard = InFlightGuard(generation);
            let result = codex_scan(&states, CodexScanScope::default());
            if let Ok(mut slot) = CODEX_SCAN_PENDING.lock() {
                *slot = Some(result);
            }
            let _ = tx.send(());
        });
    if spawned.is_err() {
        CODEX_SCAN_IN_FLIGHT.store(false, Ordering::SeqCst);
        return None;
    }
    Some(rx)
}

fn codex_take_pending() -> Option<CodexScanResult> {
    CODEX_SCAN_PENDING
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
}

/// Codex usage for this pass. The shared cache is the single source of
/// truth: recent activity is folded in first, then whatever scan result is
/// at hand, and what is served is exactly the cache. A slow scan therefore
/// only means "slightly stale" — never a blank, and never a replay of an
/// older snapshot over newer data.
pub(crate) fn collect_codex(cache: &mut CollectorCache) -> (Vec<UsageRecord>, SourceInfo) {
    if codex_background_enabled() {
        codex_refresh_recent(cache);
    }
    // `Some(timed_out)` once a scan result landed in this pass.
    let mut scan_state: Option<bool> = None;
    let mut drift = CodexDrift::default();
    if let Some(result) = codex_take_pending() {
        scan_state = Some(result.timed_out);
        drift.absorb(&result.drift);
        codex_apply_result(cache, result);
    }
    if codex_background_enabled() {
        if let Some(rx) = codex_spawn(cache) {
            if rx.recv_timeout(CODEX_SCAN_WAIT).is_ok() {
                if let Some(result) = codex_take_pending() {
                    scan_state = Some(result.timed_out);
                    drift.absorb(&result.drift);
                    codex_apply_result(cache, result);
                }
            }
        }
    }

    let (records, files) = codex_cached_records(cache);
    let status = if drift.suspicious() {
        "format_drift"
    } else if records.is_empty() {
        "degraded_scan_timeout"
    } else {
        match scan_state {
            Some(false) => "ok",
            Some(true) => "ok_scan_timeout",
            None => "cached_scan_timeout",
        }
    };
    let source = SourceInfo {
        status: Some(status.to_string()),
        files: Some(files as i64),
        records: None,
        ..Default::default()
    };
    if !records.is_empty() {
        return (records, source);
    }
    // No scan result in this pass and nothing cached yet: say so. The
    // fallback below is for a finished scan that found no rollouts.
    if scan_state.is_none() {
        return (records, source);
    }

    // No rollout data at all: SQLite `threads` table (per-thread totals).
    if status != "format_drift" {
        if let Some((records, sqlite_files)) = collect_codex_sqlite() {
            if !records.is_empty() {
                return (
                    records,
                    SourceInfo {
                        status: Some(if scan_state == Some(false) {
                            "ok_sqlite".to_string()
                        } else {
                            "ok_sqlite_scan_timeout".to_string()
                        }),
                        files: Some(sqlite_files as i64),
                        records: None,
                        ..Default::default()
                    },
                );
            }
        }
    }
    let status = match (status, scan_state) {
        ("format_drift", _) => "format_drift",
        (_, Some(false)) => "missing",
        _ => "degraded_scan_timeout",
    };
    (
        records,
        SourceInfo {
            status: Some(status.to_string()),
            files: Some(files as i64),
            records: None,
            ..Default::default()
        },
    )
}

/// Read Codex usage from the `threads` table. `tokens_used` is a per-thread
/// total — the value the macOS app surfaces when JSONL has no token data.
fn collect_codex_sqlite() -> Option<(Vec<UsageRecord>, usize)> {
    let db_path = paths::codex_sqlite_candidates()
        .into_iter()
        .find(|p| p.exists())?;
    // Read-only open; safe even while Codex is running.
    let conn = rusqlite::Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;

    let mut stmt = conn
        .prepare("select created_at, model, tokens_used from threads where tokens_used > 0")
        .ok()?;

    let rows = stmt
        .query_map([], |row| {
            let created_at: rusqlite::types::Value = row.get(0)?;
            let model: rusqlite::types::Value = row.get(1)?;
            let tokens: rusqlite::types::Value = row.get(2)?;
            Ok((created_at, model, tokens))
        })
        .ok()?;

    let mut records = Vec::new();
    for row in rows.flatten() {
        let (created_at, model, tokens) = row;
        let tokens = sqlite_value_as_f64(&tokens);
        if tokens <= 0.0 {
            continue;
        }
        let day = match sqlite_value_as_epoch_day(&created_at) {
            Some(d) => d,
            None => continue,
        };
        let usage = TokenUsageCounts {
            total_tokens: tokens as i64,
            ..Default::default()
        };
        records.push(UsageRecord {
            date: day,
            timestamp: None, // Codex SQLite threads table has no sub-day resolution
            tool: "Codex".to_string(),
            model: model_key(&sqlite_value_as_string(&model)),
            usage,
            cost_usd: None,
        });
    }

    Some((records, 1))
}

// ---------------------------------------------------------------------------
// Tests: the properties that keep Codex from drifting again
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    type Scratch = (CodexDedup, CodexDrift);

    fn bookkeeping() -> Scratch {
        (CodexDedup::default(), CodexDrift::default())
    }

    fn dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tokenstep-codex-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("fixture dir");
        dir
    }

    const T0: &str = "2026-11-20T16:00:00.000Z";

    fn meta(ts: &str, id: &str) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"id":"{id}","forked_from_id":null,"parent_thread_id":null}}}}"#
        ) + "\n"
    }

    fn model(ts: &str, name: &str) -> String {
        format!(r#"{{"timestamp":"{ts}","type":"turn_context","payload":{{"model":"{name}"}}}}"#)
            + "\n"
    }

    fn noise(ts: &str) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"response_item","payload":{{"type":"function_call_output","output":"ok"}}}}"#
        ) + "\n"
    }

    /// `token_usage_record`: the per-request row. `tokens` = (input incl. cached, cached, output).
    fn usage(ts: &str, id: &str, tokens: (i64, i64, i64)) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"token_usage_record","payload":{{"thread_id":"t","response_id":"{id}","usage":{{"input_tokens":{},"cached_input_tokens":{},"cache_write_input_tokens":0,"output_tokens":{},"reasoning_output_tokens":0,"total_tokens":{}}}}}}}"#,
            tokens.0,
            tokens.1,
            tokens.2,
            tokens.0 + tokens.2
        ) + "\n"
    }

    /// `event_msg/token_count`: session-cumulative `cum`, this request's own `last`.
    fn chain(ts: &str, cum: (i64, i64, i64), last: (i64, i64, i64)) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{},"cached_input_tokens":{},"output_tokens":{},"total_tokens":{}}},"last_token_usage":{{"input_tokens":{},"cached_input_tokens":{},"output_tokens":{},"total_tokens":{}}},"model_context_window":400000}}}}}}"#,
            cum.0,
            cum.1,
            cum.2,
            cum.0 + cum.2,
            last.0,
            last.1,
            last.2,
            last.0 + last.2
        ) + "\n"
    }

    fn head(name: &str) -> String {
        meta(T0, "019f0000-aaaa")
            + &model("2026-11-20T16:00:00.500Z", name)
            + &noise("2026-11-20T16:00:01.000Z")
    }

    /// What a request is worth on the usage page: input + output + cached/3.
    fn worth(tokens: (i64, i64, i64)) -> i64 {
        tokens.0 + tokens.2 + tokens.1 / 3
    }

    fn read(path: &Path, cache: &CollectorCache, (dedup, drift): &mut Scratch) -> Option<CodexOp> {
        let key = path.to_string_lossy().to_string();
        let states = codex_states(cache);
        codex_read_file(path, &key, states.get(&key), dedup, drift)
    }

    fn totals(cache: &CollectorCache, path: &Path) -> Vec<i64> {
        cache.files[path.to_string_lossy().as_ref()]
            .records
            .iter()
            .map(|c| c.usage.total_tokens)
            .collect()
    }

    fn scan(cache: &CollectorCache, root: &Path) -> CodexScanResult {
        let states = codex_states(cache);
        let roots = vec![root.to_path_buf()];
        codex_scan(
            &states,
            CodexScanScope {
                roots_override: Some(&roots),
                ..Default::default()
            },
        )
    }

    /// A real Codex archive (written by the CLI's compressor): 8 lines, three
    /// requests incl. one compaction request.
    const SAMPLE: &[u8] = include_bytes!("fixtures/codex_sample.jsonl");
    const SAMPLE_ZST: &[u8] = include_bytes!("fixtures/codex_sample.jsonl.zst");

    /// THE invariant: reading a rollout in pieces as it grows yields exactly
    /// what reading the finished rollout once yields. Every "fixed, then
    /// wrong again a few days later" round was this failing somewhere.
    #[test]
    fn incremental_tail_equals_full_parse() {
        let (mut scratch, mut cache) = (bookkeeping(), CollectorCache::default());
        let dir = dir("incremental");
        let live = dir.join("rollout-2026-11-20T16-00-00-019f0000-aaaa.jsonl");
        let whole = dir.join("rollout-2026-11-20T16-00-00-019f0000-bbbb.jsonl");
        let key = live.to_string_lossy().to_string();

        let part1 = head("gpt-a")
            + &chain("2026-11-20T16:00:05.000Z", (1000, 600, 50), (1000, 600, 50))
            + &usage("2026-11-20T16:00:05.100Z", "r1", (1000, 600, 50));
        // A usage row first, its chain twin right after.
        let part2 = usage("2026-11-20T16:00:20.000Z", "r2", (2000, 900, 80))
            + &chain(
                "2026-11-20T16:00:20.200Z",
                (3000, 1500, 130),
                (2000, 900, 80),
            )
            + &noise("2026-11-20T16:00:21.000Z");
        // A compaction request (usage row only), then two more requests.
        let part3 =
            "{\"timestamp\":\"2026-11-20T16:00:30.000Z\",\"type\":\"compacted\",\"payload\":{}}\n"
                .to_string()
                + &usage("2026-11-20T16:00:31.000Z", "r3-compaction", (700, 0, 30))
                + &chain(
                    "2026-11-20T16:00:40.000Z",
                    (5500, 2500, 190),
                    (2500, 1000, 60),
                )
                + &usage("2026-11-20T16:00:40.100Z", "r4", (2500, 1000, 60))
                + &usage("2026-11-20T16:00:50.000Z", "r5", (3000, 1000, 70))
                + &chain(
                    "2026-11-20T16:00:50.100Z",
                    (8500, 3500, 260),
                    (3000, 1000, 70),
                );

        // First read: the next request's line is still being written.
        let first_line = part2.find('\n').expect("part2 has lines");
        let half = &part2[..first_line / 2];
        fs::write(&live, format!("{part1}{half}")).unwrap();
        let op = read(&live, &cache, &mut scratch).expect("first read");
        codex_apply(&mut cache, vec![op]);
        assert_eq!(
            cache.files[&key].scan_offset,
            part1.len() as u64,
            "a half-written line is left for the next read, not skipped"
        );

        // The rollout grows in steps; every step is read as a tail.
        for text in [format!("{part1}{part2}"), format!("{part1}{part2}{part3}")] {
            fs::write(&live, &text).unwrap();
            let op = read(&live, &cache, &mut scratch).expect("tail read");
            assert!(
                matches!(op, CodexOp::Append { .. }),
                "an appended rollout is read as a tail"
            );
            codex_apply(&mut cache, vec![op]);
        }

        fs::write(&whole, format!("{part1}{part2}{part3}")).unwrap();
        // Its own bookkeeping: to a shared one, this file is a verbatim copy.
        let op = read(&whole, &cache, &mut bookkeeping()).expect("whole read");
        codex_apply(&mut cache, vec![op]);

        assert_eq!(
            totals(&cache, &live).len(),
            5,
            "one record per request, compaction included"
        );
        assert_eq!(
            totals(&cache, &live),
            totals(&cache, &whole),
            "tail reads and a single full read agree"
        );
        let expected: i64 = [
            (1000, 600, 50),
            (2000, 900, 80),
            (700, 0, 30),
            (2500, 1000, 60),
            (3000, 1000, 70),
        ]
        .iter()
        .map(|t| worth(*t))
        .sum();
        assert_eq!(totals(&cache, &live).iter().sum::<i64>(), expected);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Rollouts from before usage rows existed: one record per counter step.
    #[test]
    fn chain_only_rollout_counts_each_step_once() {
        let (mut scratch, mut cache) = (bookkeeping(), CollectorCache::default());
        let dir = dir("chain-only");
        let path = dir.join("rollout-2026-11-20T16-00-00-019f0000-cccc.jsonl");
        fs::write(
            &path,
            head("gpt-old")
                + &chain("2026-11-20T16:00:10.000Z", (1000, 0, 40), (1000, 0, 40))
                + &chain("2026-11-20T16:00:20.000Z", (2500, 100, 90), (1500, 100, 50))
                + &chain("2026-11-20T16:00:20.500Z", (2500, 100, 90), (1500, 100, 50))
                + &chain(
                    "2026-11-20T16:00:30.000Z",
                    (4000, 300, 150),
                    (1500, 200, 60),
                ),
        )
        .unwrap();
        let op = read(&path, &cache, &mut scratch).expect("read");
        codex_apply(&mut cache, vec![op]);
        assert_eq!(
            totals(&cache, &path),
            [1040, 1583, 1626],
            "three requests; the repeated snapshot of the second is not one"
        );
        assert!(!cache.files[path.to_string_lossy().as_ref()].codex_tur_era);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A long-lived session crossing the CLI upgrade: old-format requests
    /// come from the chain, later ones from usage rows, and the request that
    /// has both forms is counted once whichever order they were written in.
    #[test]
    fn usage_era_boundary_counts_each_request_once() {
        let (mut scratch, mut cache) = (bookkeeping(), CollectorCache::default());
        let dir = dir("boundary");
        let path = dir.join("rollout-2026-11-20T16-00-00-019f0000-dddd.jsonl");
        fs::write(
            &path,
            head("gpt-mixed")
                + &chain("2026-11-20T16:00:10.000Z", (1000, 0, 40), (1000, 0, 40))
                + &chain("2026-11-20T16:00:20.000Z", (2500, 100, 90), (1500, 100, 50))
                // request 3: chain twin written BEFORE its usage row
                + &chain("2026-11-20T16:00:30.000Z", (4000, 300, 150), (1500, 200, 60))
                + &usage("2026-11-20T16:00:30.100Z", "r3", (1500, 200, 60))
                // request 4: usage row written first
                + &usage("2026-11-20T16:00:40.000Z", "r4", (1600, 300, 70))
                + &chain("2026-11-20T16:00:40.100Z", (5600, 600, 220), (1600, 300, 70)),
        )
        .unwrap();
        let op = read(&path, &cache, &mut scratch).expect("read");
        codex_apply(&mut cache, vec![op]);
        assert_eq!(totals(&cache, &path), [1040, 1583, 1626, 1770]);
        assert!(cache.files[path.to_string_lossy().as_ref()].codex_tur_era);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A fork opens with its parent's whole history, re-stamped at the fork
    /// instant. Skipping it is why a 133-row fork is worth its own 3 requests
    /// and not 128 times that.
    #[test]
    fn copied_history_of_a_fork_is_skipped() {
        let (mut scratch, mut cache) = (bookkeeping(), CollectorCache::default());
        let dir = dir("fork");
        let path = dir.join("rollout-2026-11-20T16-00-00-019f0000-fork.jsonl");
        fs::write(
            &path,
            meta(T0, "019f0000-fork") + &model("2026-11-20T16:00:00.300Z", "gpt-fork")
                // the parent's history, three of its requests written within milliseconds
                + &chain("2026-11-20T16:00:00.400Z", (117548411, 110000000, 100000), (193621, 190000, 600))
                + &chain("2026-11-20T16:00:00.401Z", (117742129, 110190000, 100510), (193718, 190100, 610))
                + &usage("2026-11-20T16:00:00.401Z", "parent-r2", (193718, 190100, 610))
                + &chain("2026-11-20T16:00:00.402Z", (117935938, 110380000, 101020), (193809, 190200, 609))
                // … a long burst keeps going while the rows stay this close …
                + &(1..40)
                    .map(|i| chain(&format!("2026-11-20T16:00:00.{}Z", 410 + i), (117935938 + i * 200000, 110380000 + i * 100000, 101020 + i * 1000), (200000, 100000, 1000)))
                    .collect::<String>()
                // the fork's own requests, half a minute later
                + &usage("2026-11-20T16:00:48.599Z", "own-r1", (1800, 1200, 90))
                + &chain("2026-11-20T16:00:48.700Z", (126335938, 114480000, 149020), (1800, 1200, 90))
                + &usage("2026-11-20T16:00:52.087Z", "own-r2", (1900, 1300, 95))
                + &chain("2026-11-20T16:00:52.200Z", (126337838, 114481300, 149115), (1900, 1300, 95)),
        )
        .unwrap();
        let op = read(&path, &cache, &mut scratch).expect("read");
        codex_apply(&mut cache, vec![op]);
        assert_eq!(
            totals(&cache, &path),
            [worth((1800, 1200, 90)), worth((1900, 1300, 95))],
            "only the fork's own requests"
        );
        assert_eq!(scratch.1.copied_history_rows, 43);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A fork whose history is still being written is not cached half-read.
    #[test]
    fn rollout_inside_a_burst_is_not_cached() {
        let (mut scratch, cache) = (bookkeeping(), CollectorCache::default());
        let dir = dir("burst");
        let path = dir.join("rollout-2026-11-20T16-00-00-019f0000-fork.jsonl");
        fs::write(
            &path,
            meta(T0, "019f0000-fork")
                + &chain(
                    "2026-11-20T16:00:00.400Z",
                    (117548411, 110000000, 100000),
                    (193621, 190000, 600),
                )
                + &chain(
                    "2026-11-20T16:00:00.401Z",
                    (117742129, 110190000, 100510),
                    (193718, 190100, 610),
                ),
        )
        .unwrap();
        assert!(
            read(&path, &cache, &mut scratch).is_none(),
            "read again once the burst is over"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Two sessions that merely reach the same cumulative value are distinct
    /// usage and must both count. A verbatim copy of a rollout (same rows,
    /// same timestamps) must not count twice.
    #[test]
    fn equal_totals_are_not_copies_and_verbatim_copies_are_not_new() {
        let mut cache = CollectorCache::default();
        let dir = dir("copies");
        let body = |ts: &str| {
            chain(&format!("{ts}.500Z"), (34377, 0, 100), (34377, 0, 100))
                + &chain(&format!("{ts}.900Z"), (70000, 0, 200), (35623, 0, 100))
        };
        let first = dir.join("rollout-2026-11-18T03-59-28-01a1eb17.jsonl");
        let twin = dir.join("rollout-2026-11-18T04-05-18-01a1eb1d.jsonl");
        let copy = dir.join("rollout-2026-11-18T04-06-00-01a1eb99.jsonl");
        let first_text = meta("2026-11-17T19:59:28.000Z", "01a1eb17")
            + &model("2026-11-17T19:59:28.100Z", "gpt-a")
            + &body("2026-11-17T19:59:30");
        fs::write(&first, &first_text).unwrap();
        fs::write(
            &twin,
            meta("2026-11-17T20:05:19.000Z", "01a1eb1d")
                + &model("2026-11-17T20:05:19.100Z", "gpt-b")
                + &body("2026-11-17T20:05:21"),
        )
        .unwrap();
        fs::write(&copy, &first_text).unwrap();

        let result = scan(&cache, &dir);
        codex_apply(&mut cache, result.ops);
        assert_eq!(
            totals(&cache, &first).len() + totals(&cache, &copy).len(),
            2,
            "a rollout and its verbatim copy are worth one rollout"
        );
        assert_eq!(
            totals(&cache, &twin).len(),
            2,
            "the same cumulative value at another time is another session's request"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// In the usage era a copy carries the same `response_id`s.
    #[test]
    fn usage_rows_copied_into_another_rollout_are_counted_once() {
        let mut cache = CollectorCache::default();
        let dir = dir("usage-copy");
        let text = head("gpt-a")
            + &usage("2026-11-20T16:00:05.000Z", "r1", (1000, 600, 50))
            + &chain("2026-11-20T16:00:05.100Z", (1000, 600, 50), (1000, 600, 50))
            + &usage("2026-11-20T16:00:20.000Z", "r2", (2000, 900, 80));
        let original = dir.join("rollout-2026-11-20T16-00-00-019f0000-aaaa.jsonl");
        let copy = dir.join("rollout-2026-11-20T16-00-01-019f0000-bbbb.jsonl");
        fs::write(&original, &text).unwrap();
        fs::write(&copy, &text).unwrap();
        let result = scan(&cache, &dir);
        codex_apply(&mut cache, result.ops);
        let counted = totals(&cache, &original).len() + totals(&cache, &copy).len();
        assert_eq!(counted, 2, "two requests, counted once across the copy");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_reads_like_the_plain_rollout() {
        let plain = String::from_utf8(SAMPLE.to_vec()).unwrap();
        assert_eq!(
            zstd_frame_content_size(&SAMPLE_ZST[..18]),
            Some(plain.len() as u64),
            "a 2-byte content-size field carries the value minus 256"
        );
        let mut cache = CollectorCache::default();
        let dir = dir("archive");
        let plain_path = dir.join("a.jsonl");
        let archive_path = dir.join("b.jsonl.zst");
        fs::write(&plain_path, SAMPLE).unwrap();
        fs::write(&archive_path, SAMPLE_ZST).unwrap();
        for path in [&plain_path, &archive_path] {
            // Each with its own bookkeeping: same requests, two files.
            let op = read(path, &cache, &mut bookkeeping())
                .unwrap_or_else(|| panic!("read {}", path.display()));
            codex_apply(&mut cache, vec![op]);
        }
        assert_eq!(totals(&cache, &plain_path), [1250, 2380, 730]);
        assert_eq!(
            totals(&cache, &archive_path),
            totals(&cache, &plain_path),
            "the compressed rollout is worth exactly what the plain one is"
        );
        assert_eq!(
            cache.files[archive_path.to_string_lossy().as_ref()].scan_offset,
            plain.len() as u64
        );

        // And an archive without a declared size decodes just the same.
        let undeclared = dir.join("c.jsonl.zst");
        fs::write(
            &undeclared,
            ruzstd::encoding::compress_to_vec(SAMPLE, ruzstd::encoding::CompressionLevel::Fastest),
        )
        .unwrap();
        let op = read(&undeclared, &cache, &mut bookkeeping()).expect("read undeclared archive");
        codex_apply(&mut cache, vec![op]);
        assert_eq!(totals(&cache, &undeclared), totals(&cache, &plain_path));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The rollout a cached entry was read from got compressed. Its records
    /// stay, whatever was appended before compression is read as a tail, and
    /// afterwards the archive is sealed: never read again.
    #[test]
    fn compressed_rollout_keeps_its_records_and_reads_what_was_appended() {
        let (mut scratch, mut cache) = (bookkeeping(), CollectorCache::default());
        let dir = dir("migrate");
        let day = dir.join("2026").join("11").join("20");
        fs::create_dir_all(&day).unwrap();
        let plain = String::from_utf8(SAMPLE.to_vec()).unwrap();
        let live = day.join("rollout-2026-11-20T16-00-00-019f0000-aaaa.jsonl");
        let archive = day.join("rollout-2026-11-20T16-00-00-019f0000-aaaa.jsonl.zst");
        let live_key = live.to_string_lossy().to_string();
        let archive_key = archive.to_string_lossy().to_string();

        fs::write(&live, &plain).unwrap();
        let op = read(&live, &cache, &mut scratch).expect("read while plain");
        codex_apply(&mut cache, vec![op]);
        assert_eq!(totals(&cache, &live).len(), 3);

        // Compressed — after one more request had been appended.
        let grown = plain
            + &usage("2026-11-20T16:01:00.000Z", "resp_0004", (900, 100, 20))
            + &chain("2026-11-20T16:01:00.100Z", (1700, 100, 50), (900, 100, 20));
        fs::remove_file(&live).unwrap();
        fs::write(
            &archive,
            ruzstd::encoding::compress_to_vec(
                grown.as_bytes(),
                ruzstd::encoding::CompressionLevel::Fastest,
            ),
        )
        .unwrap();

        let result = scan(&cache, &dir);
        codex_apply(&mut cache, result.ops);
        assert!(
            cache.files.contains_key(&archive_key),
            "the entry moved to the archive"
        );
        assert!(!cache.files.contains_key(&live_key), "the old key is gone");
        assert_eq!(totals(&cache, &archive), [1250, 2380, 730, 953]);
        assert!(cache.files[&archive_key].codex_tur_era);

        assert!(
            scan(&cache, &dir).ops.is_empty(),
            "a sealed archive is never read again"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Archives older than the horizon are not read for the first time — but
    /// whatever is already known is kept for good.
    #[test]
    fn archives_older_than_the_horizon_are_only_read_once_known() {
        let (mut scratch, mut cache) = (bookkeeping(), CollectorCache::default());
        let dir = dir("horizon");
        let day = dir.join("2026").join("01").join("15");
        fs::create_dir_all(&day).unwrap();
        let archive = day.join("rollout-2026-01-15T08-00-00-019f0000-old.jsonl.zst");
        let key = archive.to_string_lossy().to_string();
        fs::write(&archive, SAMPLE_ZST).unwrap();

        let result = scan(&cache, &dir);
        assert!(result.ops.is_empty(), "too old to read for the first time");
        assert!(
            result.live_paths.contains(&key),
            "…but listed, so a complete pass does not prune it"
        );

        let op = read(&archive, &cache, &mut scratch).expect("read");
        codex_apply(&mut cache, vec![op]);
        let again = scan(&cache, &dir);
        assert!(!again.timed_out);
        codex_apply_result(&mut cache, again);
        assert_eq!(
            totals(&cache, &archive).len(),
            3,
            "known history is kept, however old"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// In the usage era a few `token_count` events without a usage row are
    /// twins of rows already counted: they emit nothing and the cursor waits
    /// for them. If they keep coming, the format changed and the chain takes
    /// over — without counting the waiting twin twice.
    #[test]
    fn lone_twins_wait_and_a_long_chain_run_takes_over() {
        let (mut scratch, mut cache) = (bookkeeping(), CollectorCache::default());
        let dir = dir("regime");
        let path = dir.join("rollout-2026-11-20T16-00-00-019f0000-aaaa.jsonl");
        let base = head("gpt-a") + &usage("2026-11-20T16:00:05.000Z", "r1", (1000, 600, 50));

        fs::write(&path, &base).unwrap();
        let op = read(&path, &cache, &mut scratch).expect("read");
        codex_apply(&mut cache, vec![op]);
        assert_eq!(totals(&cache, &path), [1250]);

        // The twin of r1 arrives on its own.
        let twin = chain("2026-11-20T16:00:05.100Z", (1000, 600, 50), (1000, 600, 50));
        fs::write(&path, format!("{base}{twin}")).unwrap();
        let op = read(&path, &cache, &mut scratch).expect("tail read");
        codex_apply(&mut cache, vec![op]);
        assert_eq!(totals(&cache, &path), [1250], "a lone twin adds nothing");
        assert_eq!(
            cache.files[path.to_string_lossy().as_ref()].scan_offset,
            base.len() as u64,
            "and the cursor waits for it"
        );

        // Then the usage rows stop and only the chain keeps coming.
        let run: String = (1..=25)
            .map(|i| {
                chain(
                    &format!("2026-11-20T16:01:{:02}.000Z", i),
                    (1000 + i * 100, 600 + i * 50, 50 + i * 10),
                    (100, 50, 10),
                )
            })
            .collect();
        fs::write(&path, format!("{base}{twin}{run}")).unwrap();
        let op = read(&path, &cache, &mut scratch).expect("tail read");
        codex_apply(&mut cache, vec![op]);
        assert_eq!(
            totals(&cache, &path).len(),
            26,
            "25 chain requests, the waiting twin still not one"
        );
        assert_eq!(
            totals(&cache, &path)[1..].iter().sum::<i64>(),
            25 * worth((100, 50, 10))
        );
        assert_eq!(scratch.1.regime_flips, 1);
        assert!(
            scratch.1.suspicious(),
            "a format change this big is reported"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A result computed against an entry that has moved on since is dropped,
    /// never applied on top: two readers of one rollout cannot both add.
    #[test]
    fn a_stale_tail_result_never_lands_on_a_newer_entry() {
        let mut cache = CollectorCache::default();
        let key = "C:\\fixtures\\rollout.jsonl";
        let mut entry = CachedUsageFile {
            tool: "Codex".into(),
            size: 500,
            mtime: 1.0,
            records: Vec::new(),
            codex_session: Some("s".into()),
            codex_parent_session: None,
            codex_created_at: None,
            codex_anchors: vec![],
            scan_offset: 400,
            cursor_est_rev: None,
            model_rev: Some(CODEX_MODEL_REV),
            codex_tur_era: true,
        };
        entry.records.push(CachedRecord::from(&UsageRecord {
            date: "2026-11-20".into(),
            timestamp: None,
            tool: "Codex".into(),
            model: "gpt-a".into(),
            usage: TokenUsageCounts {
                total_tokens: 7,
                ..Default::default()
            },
            cost_usd: None,
        }));
        cache.files.insert(key.to_string(), entry);
        let record = |total: i64| UsageRecord {
            date: "2026-11-20".into(),
            timestamp: None,
            tool: "Codex".into(),
            model: "gpt-a".into(),
            usage: TokenUsageCounts {
                total_tokens: total,
                ..Default::default()
            },
            cost_usd: None,
        };

        // Computed when the entry was at 300; it is at 400 by now.
        assert_eq!(
            codex_apply(
                &mut cache,
                vec![CodexOp::Append {
                    key: key.to_string(),
                    base_offset: 300,
                    records: vec![record(5)],
                    anchor: None,
                    tur_era: true,
                    scan_offset: 500,
                    size: 500,
                    mtime: 2.0,
                }]
            ),
            0
        );
        let current = &cache.files[key];
        assert_eq!((current.records.len(), current.scan_offset), (1, 400));

        // A full read that stopped earlier than what is cached is not newer.
        let stale = CodexOp::Replace {
            key: key.to_string(),
            entry: CachedUsageFile {
                tool: "Codex".into(),
                size: 350,
                mtime: 1.5,
                records: vec![],
                codex_session: None,
                codex_parent_session: None,
                codex_created_at: None,
                codex_anchors: vec![],
                scan_offset: 350,
                cursor_est_rev: None,
                model_rev: Some(CODEX_MODEL_REV),
                codex_tur_era: false,
            },
        };
        assert_eq!(codex_apply(&mut cache, vec![stale]), 0);
        assert_eq!(cache.files[key].records.len(), 1);

        // The matching baseline applies.
        assert_eq!(
            codex_apply(
                &mut cache,
                vec![CodexOp::Append {
                    key: key.to_string(),
                    base_offset: 400,
                    records: vec![record(9)],
                    anchor: None,
                    tur_era: true,
                    scan_offset: 500,
                    size: 500,
                    mtime: 2.0,
                }]
            ),
            1
        );
        let current = &cache.files[key];
        assert_eq!((current.records.len(), current.scan_offset), (2, 500));
    }

    /// A rollout shape this engine does not know is reported, never quietly
    /// skipped — the way every earlier "wrong a few days later" began.
    #[test]
    fn unknown_usage_shapes_are_reported() {
        let (mut scratch, mut cache) = (bookkeeping(), CollectorCache::default());
        let dir = dir("drift");
        let path = dir.join("rollout-2026-11-20T16-00-00-019f0000-aaaa.jsonl");
        fs::write(
            &path,
            head("gpt-a")
                + "{\"timestamp\":\"2026-11-20T16:00:03.000Z\",\"type\":\"token_usage_v2\",\"payload\":{\"usage\":{\"input_tokens\":5}}}\n"
                + "{\"timestamp\":\"2026-11-20T16:00:04.000Z\",\"type\":\"token_usage_record\",\"payload\":{\"thread_id\":\"t\"}}\n"
                + &usage("2026-11-20T16:00:05.000Z", "r1", (1000, 600, 50)),
        )
        .unwrap();
        let op = read(&path, &cache, &mut scratch).expect("read");
        codex_apply(&mut cache, vec![op]);
        assert_eq!(
            totals(&cache, &path),
            [1250],
            "the known request still counts"
        );
        assert_eq!(scratch.1.unknown_usage_lines, 1);
        assert_eq!(scratch.1.malformed_usage_lines, 1);
        assert!(scratch.1.suspicious());
        assert!(!CodexDrift::default().suspicious());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lines_are_classified_from_their_head() {
        assert_eq!(
            codex_line_kind(usage(T0, "r", (1, 0, 1)).as_bytes()),
            CodexLine::Usage
        );
        assert_eq!(
            codex_line_kind(chain(T0, (1, 0, 1), (1, 0, 1)).as_bytes()),
            CodexLine::Chain
        );
        assert_eq!(codex_line_kind(meta(T0, "s").as_bytes()), CodexLine::Meta);
        assert_eq!(codex_line_kind(model(T0, "m").as_bytes()), CodexLine::Model);
        assert_eq!(codex_line_kind(noise(T0).as_bytes()), CodexLine::Other);
        assert_eq!(codex_line_kind(b"\n"), CodexLine::Other);
        // A long line whose type sits beyond the head is still found.
        let long = format!(
            r#"{{"text":"{}","type":"event_msg","payload":{{"type":"token_count","info":{{}}}}}}"#,
            "x".repeat(5000)
        );
        assert_eq!(codex_line_kind(long.as_bytes()), CodexLine::Chain);
        // Other event types that merely mention token_count deep inside are not chain events.
        let other = format!(
            r#"{{"timestamp":"{T0}","type":"response_item","payload":{{"text":"token_count token_usage_record"}}}}"#
        );
        assert_eq!(codex_line_kind(other.as_bytes()), CodexLine::Other);
    }

    #[test]
    fn archive_header_sizes_follow_the_frame_rules() {
        assert_eq!(
            zstd_frame_content_size(&[0x28, 0xB5, 0x2F, 0xFD, 0xA0, 0x39, 0x33, 0x0E, 0x00]),
            Some(930_617)
        );
        // 1-byte field (single segment): the value itself.
        assert_eq!(
            zstd_frame_content_size(&[0x28, 0xB5, 0x2F, 0xFD, 0x20, 0x07]),
            Some(7)
        );
        // Window descriptor present, then a 4-byte size.
        assert_eq!(
            zstd_frame_content_size(&[0x28, 0xB5, 0x2F, 0xFD, 0x80, 0x00, 0x01, 0x00, 0x00, 0x00]),
            Some(1)
        );
        // Not declared.
        assert_eq!(
            zstd_frame_content_size(&[0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x00]),
            None
        );
        // Not a zstd frame.
        assert_eq!(zstd_frame_content_size(b"{\"type\""), None);
    }
}
