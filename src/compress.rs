//! Wire-level tool_result compression: rewrites Anthropic, OpenAI, and Gemini
//! request bodies through mur-compress before they leave for the upstream.
//! Fail-open — any parse or engine failure forwards the original bytes.

use crate::Provider;
use crate::codex;
use mur_compress::{CompressConfig, CompressEngine, auto_compress, retrieval_note, store_path};
use serde_json::Value;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// Content-addressed memo of `compress_text` verdicts. Claude Code resends
/// the whole transcript every turn, so nearly every block the gateway sees
/// was already judged on an earlier turn; compression is a pure function
/// of the text (given a fixed config), so the verdict can be replayed.
/// `None` is a verdict too ("leave it alone") — without negative entries
/// every under-threshold block would be re-tokenised each turn.
pub struct Memo {
    inner: Mutex<lru::LruCache<u64, Arc<Verdict>>>,
    /// Stale-collapse stubs, keyed on (reason, original text). Building one
    /// archives the original (a store write plus a full-directory eviction
    /// scan in mur-compress) and may skeletonize it, and the same superseded
    /// Read is resent on every later turn, so without this memo the stale
    /// pass cost 60x more than the compressor it sits in front of.
    stale: Mutex<lru::LruCache<u64, Arc<str>>>,
}

/// One memoised outcome. Token counts ride along so a replayed verdict
/// still contributes to the per-request token tally without re-tokenising.
struct Verdict {
    /// `Some` → replace the block with this text; `None` → leave it alone.
    text: Option<Arc<str>>,
    tokens_before: usize,
    tokens_after: usize,
}

impl Memo {
    pub fn new(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(1)).unwrap();
        Self {
            inner: Mutex::new(lru::LruCache::new(cap)),
            stale: Mutex::new(lru::LruCache::new(cap)),
        }
    }

    fn key(text: &str) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        h.finish()
    }

    /// `Some(verdict)` on hit; the outer `None` is a miss.
    fn get(&self, key: u64) -> Option<Arc<Verdict>> {
        self.inner.lock().unwrap().get(&key).cloned()
    }

    fn put(&self, key: u64, verdict: Arc<Verdict>) {
        self.inner.lock().unwrap().put(key, verdict);
    }

    /// The stub text depends on the reason as well as the text: the same
    /// bytes can be a superseded Read in one transcript and an exact
    /// duplicate in another.
    fn stale_key(reason: &StaleReason, text: &str) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        match reason {
            StaleReason::SupersededPath(path) => {
                0u8.hash(&mut h);
                path.hash(&mut h);
            }
            StaleReason::Duplicate => 1u8.hash(&mut h),
        }
        text.hash(&mut h);
        h.finish()
    }

    fn stale_get(&self, key: u64) -> Option<Arc<str>> {
        self.stale.lock().unwrap().get(&key).cloned()
    }

    fn stale_put(&self, key: u64, stub: Arc<str>) {
        self.stale.lock().unwrap().put(key, stub);
    }
}

/// Per-request accounting, logged as one line so the "why only N%?"
/// question is answerable from the proxy log instead of guesswork.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Summary {
    /// Blocks that reached `compress_text` (everything except exempt ones).
    pub blocks: usize,
    pub hit: usize,
    pub miss: usize,
    /// Skipped before the memo: fewer bytes than `min_tokens`.
    pub small: usize,
    /// Skipped before the memo: already carries a retrieval marker.
    pub marker: usize,
    /// Read / retrieve results, never compressed.
    pub exempt: usize,
    /// Blocks whose verdict was "compress" (hit or miss).
    pub fired: usize,
    /// Whether any stale tool_result was collapsed into a stub this request.
    pub stale: bool,
    /// Stale stubs served from the memo / built fresh (archive + skeleton).
    pub stale_hit: usize,
    pub stale_miss: usize,
    /// Serialized size of the body's main sections, so the log shows what a
    /// request is made of per client (system prompt / tool schemas /
    /// messages). For OpenAI-shaped bodies the system prompt lives inside
    /// `messages`, so `system_bytes` is the `role: system` part of
    /// `messages_bytes` rather than a disjoint section.
    pub system_bytes: usize,
    pub tools_bytes: usize,
    pub messages_bytes: usize,
    /// `model` from the body (Anthropic / OpenAI shapes; Gemini carries it in
    /// the path, so it stays empty there). Splits a client's main requests
    /// from its side calls, and one MUR agent from another.
    pub model: String,
    pub before: usize,
    pub after: usize,
    /// Token totals over judged blocks only (hit + miss); `small`, `marker`
    /// and `exempt` blocks are never tokenised, so they are not included.
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub took_ms: u128,
}

/// Every output-affecting setting lives in `CompressConfig` and it is
/// `Serialize`, so its JSON form is the fingerprint. The memo is only
/// valid beside the engine it was built with; when this changes both are
/// rebuilt together.
pub fn config_fingerprint(cfg: &CompressConfig) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(cfg).unwrap_or_default().hash(&mut h);
    h.finish()
}

/// Why a `tool_result` was collapsed into a stub — drives the wording so the
/// model understands what happened without needing to retrieve the original.
enum StaleReason {
    /// A later `Read`/`Edit`/`Write`/`NotebookEdit` of the same file appears
    /// further along in the conversation; this one's view is out of date.
    SupersededPath(String),
    /// Byte-identical to a later tool result (e.g. a re-run build/test with
    /// unchanged output).
    Duplicate,
}

/// Extract the plain text of a `tool_result`'s `content` field, but only when
/// it is *purely* text (a bare string, or an array of only `type: "text"`
/// items). Mixed content (text alongside an image, say) is left `None` so
/// the caller never risks dropping a non-text sibling by overwriting the
/// whole field with a string.
fn extract_tool_result_text(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            if items.is_empty()
                || !items
                    .iter()
                    .all(|i| i.get("type").and_then(|t| t.as_str()) == Some("text"))
            {
                return None;
            }
            Some(
                items
                    .iter()
                    .filter_map(|i| i.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
        _ => None,
    }
}

/// Fill [`Summary`]'s composition fields from a parsed body. Serialising the
/// three subtrees costs about as much as one full serialise (~3 ms per MB),
/// so callers only run it when the summary line will actually be emitted.
fn note_composition(root: &Value, summary: &mut Summary) {
    summary.model = root
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or_default()
        .to_string();
    let size = |v: Option<&Value>| {
        v.and_then(|v| serde_json::to_vec(v).ok())
            .map_or(0, |b| b.len())
    };
    // Anthropic: system / tools / messages. Gemini: systemInstruction /
    // tools / contents. OpenAI: tools / messages, system inside messages.
    summary.system_bytes = size(root.get("system")).max(size(root.get("systemInstruction")));
    summary.tools_bytes = size(root.get("tools"));
    let msgs = root
        .get("messages")
        .or_else(|| root.get("contents"))
        .or_else(|| root.get("input"));
    summary.messages_bytes = size(msgs);
    if summary.system_bytes == 0
        && let Some(arr) = msgs.and_then(|m| m.as_array())
    {
        summary.system_bytes = arr
            .iter()
            .filter(|m| {
                matches!(
                    m.get("role").and_then(|r| r.as_str()),
                    Some("system" | "developer")
                )
            })
            .map(|m| size(Some(m)))
            .sum();
    }
}

/// Build the replacement text for a collapsed `tool_result`. Archives the
/// original unconditionally so it stays recoverable via `mur_retrieve`
/// whenever the store write succeeds; falls back to a non-retrievable note
/// (still fine — the content was stale, not lost information the model
/// currently needs).
///
/// For a superseded file Read, also tries to skeletonize the stale content
/// (imports/signatures/types kept, function bodies elided) and inlines it
/// below the marker — a denser *summary* than the plain note, at no extra
/// retrieval hop, for content that's already dead (never the most recent
/// view of a path, so no Edit anchor risk). Falls back to the plain marker
/// when the extension isn't recognized or there's nothing worth eliding.
fn stale_stub(
    engine: &CompressEngine,
    memo: &Memo,
    summary: &mut Summary,
    reason: &StaleReason,
    original: &str,
) -> String {
    let key = Memo::stale_key(reason, original);
    if let Some(stub) = memo.stale_get(key) {
        summary.stale_hit += 1;
        return stub.to_string();
    }
    summary.stale_miss += 1;
    let (what, skeleton) = match reason {
        StaleReason::SupersededPath(path) => (
            format!(
                "superseded: a later read or edit of {path} appears further below in this conversation"
            ),
            mur_compress::skeleton::skeletonize(original, path),
        ),
        StaleReason::Duplicate => (
            "identical to a later tool result in this conversation".to_string(),
            None,
        ),
    };
    let marker = match engine.archive(original) {
        Some(hash) => format!("[{what}. {}]", retrieval_note(Some(&hash), None)),
        None => format!("[{what}]"),
    };
    let stub = match skeleton {
        Some(sk) => format!("{marker}\n\n{sk}"),
        None => marker,
    };
    memo.stale_put(key, Arc::from(stub.as_str()));
    stub
}

/// One collapsible `tool_result`/`functionResponse`, stripped of any
/// provider-specific locator so the decision logic in
/// [`compute_stale_reasons`] is shared across Anthropic/OpenAI/Gemini.
struct StaleCandidate {
    path: Option<String>,
    /// What the call asked to see, from [`view_key`].
    view: String,
    is_read: bool,
    text: String,
}

/// Whether `name` is a file-read tool: Claude Code's `Read`, or the MUR
/// agent runtime's `read_file` (bare, or in `mcp__<server>__read_file` wire
/// form). Both mean the model asked to SEE those bytes.
fn is_read_tool(name: &str) -> bool {
    name == "Read" || name == "read_file" || name.ends_with("__read_file")
}

/// The file a read tool targeted, whichever key the tool uses: Claude Code's
/// `Read` says `file_path`, the MUR runtime's `read_file` says `path`.
fn file_path_of(input: Option<&Value>) -> Option<String> {
    let input = input?;
    input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(|p| p.as_str())
        .map(String::from)
}

/// The identity of what a read asked to see: the tool name plus its whole
/// input. Two reads with the same view show the same bytes (barring an edit
/// in between), so the earlier is stale; a different slice of the same file
/// (`offset`/`limit`) is a different view and stays. Collapsing an earlier
/// slice because a later one exists sent the model back to re-read lines it
/// already had, slice after slice. `Value` keeps object keys sorted (no
/// `preserve_order` feature), so the key is independent of the order the
/// model emitted them in. Non-read calls are never compared by view, so
/// their input (a whole file, for `Write`) is not serialised.
fn view_key(name: &str, input: Option<&Value>) -> String {
    if !is_read_tool(name) {
        return String::new();
    }
    let input = input.map(Value::to_string).unwrap_or_default();
    format!("{name}\u{1f}{input}")
}

/// Decide which `candidates` (in transcript order) are provably stale: a
/// Read whose file was edited later, a Read whose exact view was read again
/// later, or a byte-exact duplicate of a later result. The most recent copy
/// of any given view, and every non-Read result, is left alone (`None`) —
/// that's the content an in-flight `Edit`'s `old_string` may still anchor
/// against. Purely a function of the input order/content, so repeated calls
/// on the same transcript prefix produce identical decisions (stable under
/// prefix caching); a collapse decision can only flip forward in time, the
/// one turn a superseding event first appears.
fn compute_stale_reasons(candidates: &[StaleCandidate]) -> Vec<Option<StaleReason>> {
    // Last non-read event (an Edit, a Write, …) per path and last read per
    // view: a Read behind either slot is provably superseded.
    let mut path_last_touch: HashMap<&str, usize> = HashMap::new();
    let mut view_last_idx: HashMap<&str, usize> = HashMap::new();
    for (i, c) in candidates.iter().enumerate() {
        if c.is_read {
            view_last_idx.insert(c.view.as_str(), i);
        } else if let Some(p) = &c.path {
            path_last_touch.insert(p.as_str(), i);
        }
    }

    let mut reason: Vec<Option<StaleReason>> = (0..candidates.len()).map(|_| None).collect();
    for (i, c) in candidates.iter().enumerate() {
        if c.is_read
            && let Some(p) = &c.path
            && (path_last_touch.get(p.as_str()).is_some_and(|&t| t > i)
                || view_last_idx.get(c.view.as_str()) != Some(&i))
        {
            reason[i] = Some(StaleReason::SupersededPath(p.clone()));
        }
    }
    // Exact-duplicate pass: among candidates not already superseded, an
    // earlier byte-identical text is a stale rerun of a later one.
    // Transcript-sized result counts are small enough that O(n^2) is fine.
    for i in 0..candidates.len() {
        if reason[i].is_some() {
            continue;
        }
        for j in (i + 1)..candidates.len() {
            if reason[j].is_none() && candidates[i].text == candidates[j].text {
                reason[i] = Some(StaleReason::Duplicate);
                break;
            }
        }
    }
    reason
}

/// Collapse `tool_result` blocks in Anthropic `messages` that
/// [`compute_stale_reasons`] finds stale into a short stub.
fn collapse_stale_tool_results_anthropic(
    engine: &CompressEngine,
    memo: &Memo,
    summary: &mut Summary,
    root: &mut Value,
) -> bool {
    let Some(messages) = root.get("messages").and_then(|m| m.as_array()) else {
        return false;
    };

    // tool_use_id -> (tool name, file_path if any, view)
    let mut tool_meta: HashMap<String, (String, Option<String>, String)> = HashMap::new();
    for msg in messages {
        if msg.get("role").and_then(|r| r.as_str()) != Some("assistant") {
            continue;
        }
        let Some(content) = msg.get("content").and_then(|c| c.as_array()) else {
            continue;
        };
        for block in content {
            if block.get("type").and_then(|t| t.as_str()) != Some("tool_use") {
                continue;
            }
            let Some(id) = block.get("id").and_then(|i| i.as_str()) else {
                continue;
            };
            let name = block
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or_default()
                .to_string();
            let input = block.get("input");
            let view = view_key(&name, input);
            tool_meta.insert(id.to_string(), (name, file_path_of(input), view));
        }
    }
    if tool_meta.is_empty() {
        return false;
    }

    let mut locators: Vec<(usize, usize)> = Vec::new(); // (msg_idx, block_idx)
    let mut candidates: Vec<StaleCandidate> = Vec::new();
    for (msg_idx, msg) in messages.iter().enumerate() {
        let Some(content) = msg.get("content").and_then(|c| c.as_array()) else {
            continue;
        };
        for (block_idx, block) in content.iter().enumerate() {
            if block.get("type").and_then(|t| t.as_str()) != Some("tool_result") {
                continue;
            }
            let Some(tool_use_id) = block.get("tool_use_id").and_then(|t| t.as_str()) else {
                continue;
            };
            let Some((name, path, view)) = tool_meta.get(tool_use_id) else {
                continue;
            };
            let Some(inner) = block.get("content") else {
                continue;
            };
            let Some(text) = extract_tool_result_text(inner) else {
                continue;
            };
            if text.is_empty() || has_retrieve_marker(&text) {
                continue;
            }
            locators.push((msg_idx, block_idx));
            candidates.push(StaleCandidate {
                path: path.clone(),
                view: view.clone(),
                is_read: is_read_tool(name),
                text,
            });
        }
    }

    let reasons = compute_stale_reasons(&candidates);
    let mut changed = false;
    // Safe: `messages` (immutable) above is dropped before this call by NLL,
    // since `locators`/`candidates`/`reasons` only hold owned data.
    let messages_mut = root
        .get_mut("messages")
        .and_then(|m| m.as_array_mut())
        .expect("messages array checked present above");
    for (i, &(msg_idx, block_idx)) in locators.iter().enumerate() {
        let Some(r) = &reasons[i] else { continue };
        let stub = stale_stub(engine, memo, summary, r, &candidates[i].text);
        if let Some(content_field) = messages_mut
            .get_mut(msg_idx)
            .and_then(|m| m.get_mut("content"))
            .and_then(|c| c.get_mut(block_idx))
            .and_then(|b| b.get_mut("content"))
        {
            *content_field = Value::String(stub);
            changed = true;
        }
    }
    changed
}

/// Collapse stale `role: "tool"` results in OpenAI `messages`. Matching is
/// by `tool_call_id`, same as the wire protocol itself, so it's exact even
/// when multiple calls target the same file.
fn collapse_stale_tool_results_openai(
    engine: &CompressEngine,
    memo: &Memo,
    summary: &mut Summary,
    root: &mut Value,
) -> bool {
    let Some(messages) = root.get("messages").and_then(|m| m.as_array()) else {
        return false;
    };

    // tool_call_id -> (function name, file_path if any, view)
    let mut tool_meta: HashMap<String, (String, Option<String>, String)> = HashMap::new();
    for msg in messages {
        let Some(calls) = msg.get("tool_calls").and_then(|c| c.as_array()) else {
            continue;
        };
        for call in calls {
            let Some(id) = call.get("id").and_then(|i| i.as_str()) else {
                continue;
            };
            let Some(func) = call.get("function") else {
                continue;
            };
            let name = func
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or_default()
                .to_string();
            // `arguments` is a JSON-encoded string per the OpenAI wire format.
            let args = func
                .get("arguments")
                .and_then(|a| a.as_str())
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            let view = view_key(&name, args.as_ref());
            tool_meta.insert(id.to_string(), (name, file_path_of(args.as_ref()), view));
        }
    }
    if tool_meta.is_empty() {
        return false;
    }

    let mut locators: Vec<usize> = Vec::new(); // msg_idx
    let mut candidates: Vec<StaleCandidate> = Vec::new();
    for (msg_idx, msg) in messages.iter().enumerate() {
        if msg.get("role").and_then(|r| r.as_str()) != Some("tool") {
            continue;
        }
        let Some(tool_call_id) = msg.get("tool_call_id").and_then(|t| t.as_str()) else {
            continue;
        };
        let Some((name, path, view)) = tool_meta.get(tool_call_id) else {
            continue;
        };
        let Some(content) = msg.get("content") else {
            continue;
        };
        let Some(text) = extract_tool_result_text(content) else {
            continue;
        };
        if text.is_empty() || has_retrieve_marker(&text) {
            continue;
        }
        locators.push(msg_idx);
        candidates.push(StaleCandidate {
            path: path.clone(),
            view: view.clone(),
            is_read: is_read_tool(name),
            text,
        });
    }

    let reasons = compute_stale_reasons(&candidates);
    let mut changed = false;
    let messages_mut = root
        .get_mut("messages")
        .and_then(|m| m.as_array_mut())
        .expect("messages array checked present above");
    for (i, &msg_idx) in locators.iter().enumerate() {
        let Some(r) = &reasons[i] else { continue };
        let stub = stale_stub(engine, memo, summary, r, &candidates[i].text);
        if let Some(content_field) = messages_mut
            .get_mut(msg_idx)
            .and_then(|m| m.get_mut("content"))
        {
            *content_field = Value::String(stub);
            changed = true;
        }
    }
    changed
}

/// Collapse stale `functionResponse` parts in Gemini `contents`. Gemini has
/// no call/response id on the wire — matching is FIFO per function name (the
/// order responses are sent back in), which is exact as long as calls to the
/// same function are answered in the order they were issued (true for any
/// well-formed transcript: a response always follows its own call).
fn collapse_stale_tool_results_gemini(
    engine: &CompressEngine,
    memo: &Memo,
    summary: &mut Summary,
    root: &mut Value,
) -> bool {
    let Some(contents) = root.get("contents").and_then(|c| c.as_array()) else {
        return false;
    };

    // function name -> (file_path if any, view) per call still awaiting its
    // response, FIFO
    let mut pending_meta: HashMap<String, std::collections::VecDeque<(Option<String>, String)>> =
        HashMap::new();
    let mut locators: Vec<(usize, usize)> = Vec::new(); // (content_idx, part_idx)
    let mut candidates: Vec<StaleCandidate> = Vec::new();
    for (content_idx, content_item) in contents.iter().enumerate() {
        let Some(parts) = content_item.get("parts").and_then(|p| p.as_array()) else {
            continue;
        };
        for (part_idx, part) in parts.iter().enumerate() {
            if let Some(fc) = part.get("functionCall") {
                let name = fc
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or_default()
                    .to_string();
                let args = fc.get("args");
                let view = view_key(&name, args);
                pending_meta
                    .entry(name)
                    .or_default()
                    .push_back((file_path_of(args), view));
                continue;
            }
            let Some(fr) = part.get("functionResponse") else {
                continue;
            };
            let name = fr.get("name").and_then(|n| n.as_str()).unwrap_or_default();
            let (path, view) = pending_meta
                .get_mut(name)
                .and_then(|q| q.pop_front())
                .unwrap_or_default();
            let Some(response) = fr.get("response") else {
                continue;
            };
            let text = match response {
                Value::String(s) => s.clone(),
                Value::Object(obj) => match obj.get("result") {
                    Some(Value::String(s)) => s.clone(),
                    _ => continue,
                },
                _ => continue,
            };
            if text.is_empty() || has_retrieve_marker(&text) {
                continue;
            }
            locators.push((content_idx, part_idx));
            candidates.push(StaleCandidate {
                path,
                view,
                is_read: is_read_tool(name),
                text,
            });
        }
    }
    if candidates.is_empty() {
        return false;
    }

    let reasons = compute_stale_reasons(&candidates);
    let mut changed = false;
    let contents_mut = root
        .get_mut("contents")
        .and_then(|c| c.as_array_mut())
        .expect("contents array checked present above");
    for (i, &(content_idx, part_idx)) in locators.iter().enumerate() {
        let Some(r) = &reasons[i] else { continue };
        let stub = stale_stub(engine, memo, summary, r, &candidates[i].text);
        let Some(part) = contents_mut
            .get_mut(content_idx)
            .and_then(|c| c.get_mut("parts"))
            .and_then(|p| p.get_mut(part_idx))
            .and_then(|p| p.get_mut("functionResponse"))
        else {
            continue;
        };
        match part.get_mut("response") {
            Some(r @ Value::String(_)) => {
                *r = Value::String(stub);
                changed = true;
            }
            Some(Value::Object(obj)) => {
                obj.insert("result".to_string(), Value::String(stub));
                changed = true;
            }
            _ => {}
        }
    }
    changed
}

/// Paths whose bodies we compress, per provider.
/// `count_tokens` (and Gemini's `:countTokens`) are deliberately excluded —
/// their bodies never reach the model, and they run on a hot path.
/// The client over-counting context (vs the compressed send) is the fail-safe direction.
pub fn should_compress(path: &str, provider: Provider) -> bool {
    match provider {
        Provider::Anthropic => path == "/v1/messages" || path.starts_with("/v1/messages?"),
        Provider::OpenAI => {
            path == "/v1/chat/completions" || path.starts_with("/v1/chat/completions?")
        }
        Provider::Gemini => {
            path.starts_with("/v1beta/models/")
                && (path.contains(":generateContent") || path.contains(":streamGenerateContent"))
        }
        // The translated path's inbound body is a Chat Completions body, so
        // the existing OpenAI rewriter understands it as-is — provided
        // compression runs *before* translation. The raw /v1/responses
        // passthrough stays uncompressed, as stage 1 decided.
        Provider::Codex => codex::should_translate(path),
    }
}

/// True if `text` already carries a mur-compress retrieval marker
/// (`hash=` followed by 16+ hex chars). Over-matching is fail-safe: a
/// skipped block just stays uncompressed.
pub fn has_retrieve_marker(text: &str) -> bool {
    let mut rest = text;
    while let Some(i) = rest.find("hash=") {
        let tail = &rest[i + 5..];
        let hex_start = tail.strip_prefix('"').unwrap_or(tail);
        if hex_start
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .count()
            >= 16
        {
            return true;
        }
        rest = tail;
    }
    false
}

/// Compress oversized `tool_result` text in `body`. Returns `Some(bytes)`
/// iff at least one block was replaced; `None` means "forward the original".
/// Sibling fields (`tool_use_id`, `is_error`, `cache_control`) survive
/// because mutation is in place — only text payloads are swapped.
/// Whether a tool call's output must reach the model verbatim: a file read,
/// or a retrieval of already-archived text. Compressing a retrieval archives
/// the original again under a new hash, so it can never be read back. Mirrors
/// `is_own_compress_tool` in mur's Claude Code hook.
fn is_verbatim_tool(name: &str, input: Option<&Value>) -> bool {
    if is_read_tool(name) || name.ends_with("mur_retrieve") {
        return true;
    }
    let Some(command) = input
        .and_then(|i| i.get("command"))
        .and_then(|c| c.as_str())
    else {
        return false;
    };
    let words: Vec<&str> = command.split_whitespace().collect();
    words
        .windows(2)
        .any(|w| (w[0] == "mur" || w[0].ends_with("/mur")) && w[1] == "retrieve")
}

/// `tool_use` ids whose results [`is_verbatim_tool`] exempts.
fn exempt_tool_use_ids_anthropic(messages: &[Value]) -> std::collections::HashSet<String> {
    messages
        .iter()
        .filter_map(|m| m.get("content").and_then(|c| c.as_array()))
        .flatten()
        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_use"))
        .filter(|b| {
            let name = b.get("name").and_then(|n| n.as_str()).unwrap_or_default();
            is_verbatim_tool(name, b.get("input"))
        })
        .filter_map(|b| b.get("id").and_then(|i| i.as_str()).map(String::from))
        .collect()
}

/// `tool_call_id`s whose results [`is_verbatim_tool`] exempts (OpenAI /
/// Codex wire format: `arguments` is a JSON-encoded string).
fn exempt_tool_call_ids_openai(messages: &[Value]) -> std::collections::HashSet<String> {
    messages
        .iter()
        .filter_map(|m| m.get("tool_calls").and_then(|c| c.as_array()))
        .flatten()
        .filter(|call| {
            let Some(func) = call.get("function") else {
                return false;
            };
            let name = func
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or_default();
            let args = func
                .get("arguments")
                .and_then(|a| a.as_str())
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            is_verbatim_tool(name, args.as_ref())
        })
        .filter_map(|call| call.get("id").and_then(|i| i.as_str()).map(String::from))
        .collect()
}

#[cfg(test)]
fn rewrite_tool_results_anthropic(
    engine: &CompressEngine,
    min_tokens: usize,
    body: &[u8],
) -> Option<Vec<u8>> {
    let memo = Memo::new(1);
    let mut summary = Summary::default();
    rewrite_anthropic_with(engine, min_tokens, &memo, &mut summary, body)
}

fn rewrite_anthropic_with(
    engine: &CompressEngine,
    min_tokens: usize,
    memo: &Memo,
    summary: &mut Summary,
    body: &[u8],
) -> Option<Vec<u8>> {
    let mut root: Value = serde_json::from_slice(body).ok()?;
    if tracing::enabled!(tracing::Level::DEBUG) {
        note_composition(&root, summary);
    }
    let mut changed = collapse_stale_tool_results_anthropic(engine, memo, summary, &mut root);
    summary.stale = changed;
    let Some(messages) = root.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return changed.then(|| serde_json::to_vec(&root).ok()).flatten();
    };
    let exempt = exempt_tool_use_ids_anthropic(messages);
    for msg in messages.iter_mut() {
        let Some(content) = msg.get_mut("content").and_then(|c| c.as_array_mut()) else {
            continue;
        };
        for block in content.iter_mut() {
            if block.get("type").and_then(|t| t.as_str()) != Some("tool_result") {
                continue;
            }
            if block
                .get("tool_use_id")
                .and_then(|t| t.as_str())
                .is_some_and(|id| exempt.contains(id))
            {
                summary.exempt += 1;
                continue;
            }
            let Some(inner) = block.get_mut("content") else {
                continue;
            };
            match inner {
                Value::String(s) => changed |= compress_text(engine, min_tokens, memo, summary, s),
                Value::Array(items) => {
                    for item in items.iter_mut() {
                        if item.get("type").and_then(|t| t.as_str()) != Some("text") {
                            continue;
                        }
                        if let Some(Value::String(s)) = item.get_mut("text") {
                            changed |= compress_text(engine, min_tokens, memo, summary, s);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_vec(&root).ok()
}

/// Compress oversized `content` fields in OpenAI `role: "tool"` messages.
/// Sibling fields (`role`, `tool_call_id`) are preserved in-place.
#[cfg(test)]
fn rewrite_tool_results_openai(
    engine: &CompressEngine,
    min_tokens: usize,
    body: &[u8],
) -> Option<Vec<u8>> {
    let memo = Memo::new(1);
    let mut summary = Summary::default();
    rewrite_openai_with(engine, min_tokens, &memo, &mut summary, body)
}

fn rewrite_openai_with(
    engine: &CompressEngine,
    min_tokens: usize,
    memo: &Memo,
    summary: &mut Summary,
    body: &[u8],
) -> Option<Vec<u8>> {
    let mut root: Value = serde_json::from_slice(body).ok()?;
    if tracing::enabled!(tracing::Level::DEBUG) {
        note_composition(&root, summary);
    }
    let mut changed = collapse_stale_tool_results_openai(engine, memo, summary, &mut root);
    summary.stale = changed;
    let Some(messages) = root.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return changed.then(|| serde_json::to_vec(&root).ok()).flatten();
    };
    let exempt = exempt_tool_call_ids_openai(messages);
    for msg in messages.iter_mut() {
        if msg.get("role").and_then(|r| r.as_str()) != Some("tool") {
            continue;
        }
        if msg
            .get("tool_call_id")
            .and_then(|t| t.as_str())
            .is_some_and(|id| exempt.contains(id))
        {
            summary.exempt += 1;
            continue;
        }
        let Some(content) = msg.get_mut("content") else {
            continue;
        };
        match content {
            Value::String(s) => changed |= compress_text(engine, min_tokens, memo, summary, s),
            Value::Array(items) => {
                for item in items.iter_mut() {
                    if item.get("type").and_then(|t| t.as_str()) != Some("text") {
                        continue;
                    }
                    if let Some(Value::String(s)) = item.get_mut("text") {
                        changed |= compress_text(engine, min_tokens, memo, summary, s);
                    }
                }
            }
            _ => {}
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_vec(&root).ok()
}

/// Compress oversized `functionResponse` parts in Gemini request bodies.
/// The `functionResponse.response` field is either a string or an object
/// with a `result` key — both are handled. Sibling fields (`name`) survive.
#[cfg(test)]
fn rewrite_tool_results_gemini(
    engine: &CompressEngine,
    min_tokens: usize,
    body: &[u8],
) -> Option<Vec<u8>> {
    let memo = Memo::new(1);
    let mut summary = Summary::default();
    rewrite_gemini_with(engine, min_tokens, &memo, &mut summary, body)
}

fn rewrite_gemini_with(
    engine: &CompressEngine,
    min_tokens: usize,
    memo: &Memo,
    summary: &mut Summary,
    body: &[u8],
) -> Option<Vec<u8>> {
    let mut root: Value = serde_json::from_slice(body).ok()?;
    if tracing::enabled!(tracing::Level::DEBUG) {
        note_composition(&root, summary);
    }
    let mut changed = collapse_stale_tool_results_gemini(engine, memo, summary, &mut root);
    summary.stale = changed;
    let Some(contents) = root.get_mut("contents").and_then(|c| c.as_array_mut()) else {
        return changed.then(|| serde_json::to_vec(&root).ok()).flatten();
    };
    for content_item in contents.iter_mut() {
        let Some(parts) = content_item.get_mut("parts").and_then(|p| p.as_array_mut()) else {
            continue;
        };
        for part in parts.iter_mut() {
            let Some(fr) = part.get_mut("functionResponse") else {
                continue;
            };
            // Gemini pairs results by function name, not id; args live on
            // the earlier `functionCall`, so only name-based exemptions apply.
            let name = fr.get("name").and_then(|n| n.as_str()).unwrap_or_default();
            if is_verbatim_tool(name, None) {
                summary.exempt += 1;
                continue;
            }
            let Some(response) = fr.get_mut("response") else {
                continue;
            };
            match response {
                Value::String(s) => changed |= compress_text(engine, min_tokens, memo, summary, s),
                Value::Object(obj) => {
                    if let Some(Value::String(s)) = obj.get_mut("result") {
                        changed |= compress_text(engine, min_tokens, memo, summary, s);
                    }
                }
                _ => {}
            }
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_vec(&root).ok()
}

/// Replace `s` with its compressed form when compression fires.
/// Returns true iff replaced.
fn compress_text(
    engine: &CompressEngine,
    min_tokens: usize,
    memo: &Memo,
    summary: &mut Summary,
    s: &mut String,
) -> bool {
    summary.blocks += 1;
    // A BPE token is at least one byte, so fewer bytes than `min_tokens`
    // means fewer tokens: skip without tokenising or touching the memo.
    if s.len() < min_tokens {
        summary.small += 1;
        return false;
    }
    if has_retrieve_marker(s) {
        summary.marker += 1;
        return false;
    }
    let key = Memo::key(s);
    let verdict = match memo.get(key) {
        Some(v) => {
            summary.hit += 1;
            v
        }
        None => {
            summary.miss += 1;
            let out = auto_compress(engine, s, None, min_tokens);
            let text = out.fired.then(|| {
                let text = match out.hash.as_deref() {
                    Some(h) => format!("{}\n[{}]", out.text, retrieval_note(Some(h), None)),
                    None => out.text,
                };
                Arc::<str>::from(text)
            });
            let v = Arc::new(Verdict {
                text,
                tokens_before: out.original_tokens,
                tokens_after: out.compressed_tokens,
            });
            memo.put(key, Arc::clone(&v));
            v
        }
    };
    summary.tokens_before += verdict.tokens_before;
    summary.tokens_after += verdict.tokens_after;
    match &verdict.text {
        Some(text) => {
            summary.fired += 1;
            *s = text.to_string();
            true
        }
        None => false,
    }
}

/// mur's home resolution, mirrored: `MUR_HOME` env else `~/.mur`.
fn mur_home() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("MUR_HOME") {
        return Some(PathBuf::from(v));
    }
    directories::BaseDirs::new().map(|b| b.home_dir().join(".mur"))
}

/// Engine + memo that outlive a single request, one pair per CCR store.
///
/// The engine is rooted at the store mur itself reads (see
/// [`store_dir_for`]), so `mur_retrieve` recovers proxy-compressed blocks.
/// Building it loads the tiktoken BPE (~40 ms), which is why it is not
/// per-request. The memo is bound to its engine's store, not shared across
/// stores: a memoised stub quotes a hash that exists only in the store that
/// archived it, so replaying it for another agent would hand that agent a
/// hash it cannot retrieve.
struct Shared {
    engine: CompressEngine,
    min_tokens: usize,
    memo: Memo,
}

/// Upper bound on memoised verdicts per store. Values are compressed blocks
/// (a few KB each), so the worst case is a few tens of MB per store.
const MEMO_CAPACITY: usize = 8192;

/// Upper bound on stores with a live engine + memo. One per agent that
/// routes through this gateway, plus the shared store; past this the least
/// recently used is dropped and rebuilt on its next request. Together with
/// [`MEMO_CAPACITY`] this bounds the gateway's memo memory.
const MAX_STORES: usize = 16;

/// Engines keyed by store directory, all built from one config. A changed
/// fingerprint clears every entry, so an engine and its memo are always
/// rebuilt together, never one without the other.
struct Engines {
    fingerprint: u64,
    by_store: lru::LruCache<PathBuf, Arc<Shared>>,
}

static ENGINES: OnceLock<Mutex<Option<Engines>>> = OnceLock::new();

/// The store a request's offloads go to: the agent named by the
/// `x-mur-agent` header when that agent exists, else the shared store.
///
/// The existence check matters: `CompressEngine::new` creates its directory,
/// so without it any header value that is a valid name would conjure a
/// `compress-agents/<name>/` store no agent owns — and that a future agent of
/// that name would inherit.
fn store_dir_for(home: &Path, agent: Option<&str>) -> PathBuf {
    agent
        .map(str::trim)
        .filter(|a| home.join(store_path::AGENTS_DIR).join(a).is_dir())
        .and_then(|a| store_path::agent_store_dir(home, a))
        .unwrap_or_else(|| store_path::shared_store_dir(home))
}

/// Returns `None` (→ passthrough) when mur config disables compression or
/// the store can't be opened. Config is re-read every call (it is a
/// sub-millisecond file read) so edits take effect without a restart.
fn shared_engine(agent: Option<&str>) -> Option<Arc<Shared>> {
    let home = mur_home()?;
    let cfg = CompressConfig::load(&home);
    if !cfg.enabled || !cfg.auto.enabled {
        return None;
    }
    let fingerprint = config_fingerprint(&cfg);
    let dir = store_dir_for(&home, agent);
    let slot = ENGINES.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap();
    let rebuild = guard.as_ref().is_some_and(|e| e.fingerprint != fingerprint);
    let engines = match guard.as_mut() {
        Some(e) if e.fingerprint == fingerprint => e,
        _ => guard.insert(Engines {
            fingerprint,
            by_store: lru::LruCache::new(NonZeroUsize::new(MAX_STORES).unwrap()),
        }),
    };
    if let Some(s) = engines.by_store.get(&dir) {
        return Some(Arc::clone(s));
    }
    let min_tokens = cfg.auto.min_tokens;
    let per_agent = dir != store_path::shared_store_dir(&home);
    let cfg = if per_agent {
        cfg.for_agent_store()
    } else {
        cfg
    };
    let engine = CompressEngine::new(&dir, cfg).ok()?;
    // One line per (re)build, so cold starts are countable from the log.
    // Expected once per store per process; more means the fingerprint moved
    // at runtime or more than MAX_STORES agents are routing through here.
    tracing::info!(
        fingerprint,
        rebuild,
        store = %dir.display(),
        "compress engine built"
    );
    let shared = Arc::new(Shared {
        engine,
        min_tokens,
        memo: Memo::new(MEMO_CAPACITY),
    });
    engines.by_store.put(dir, Arc::clone(&shared));
    Some(shared)
}

/// Outcome of [`rewrite_request_body`]: the rewritten body (or `None` to
/// forward the original) plus the token delta the rewrite achieved, so the
/// caller can relate it to the whole-body count without re-running
/// compression.
pub struct Rewrite {
    pub body: Option<Vec<u8>>,
    pub tokens_saved: usize,
}

/// Fail-open entry point for `forward()`. Always logs one summary line.
///
/// `agent` is the `x-mur-agent` header value: offloads go to that agent's
/// own CCR store when it names an existing agent, else to the shared one.
pub fn rewrite_request_body(
    body: &[u8],
    provider: Provider,
    client: &str,
    agent: Option<&str>,
) -> Rewrite {
    let Some(shared) = shared_engine(agent) else {
        return Rewrite {
            body: None,
            tokens_saved: 0,
        };
    };
    let started = Instant::now();
    let mut summary = Summary::default();
    let (engine, min_tokens, memo) = (&shared.engine, shared.min_tokens, &shared.memo);
    let out = match provider {
        Provider::Anthropic => rewrite_anthropic_with(engine, min_tokens, memo, &mut summary, body),
        Provider::OpenAI | Provider::Codex => {
            rewrite_openai_with(engine, min_tokens, memo, &mut summary, body)
        }
        Provider::Gemini => rewrite_gemini_with(engine, min_tokens, memo, &mut summary, body),
    };
    summary.before = body.len();
    summary.after = out.as_ref().map_or(body.len(), Vec::len);
    summary.took_ms = started.elapsed().as_millis();
    tracing::debug!(
        client,
        agent = agent.unwrap_or("none"),
        model = %summary.model,
        system_bytes = summary.system_bytes,
        tools_bytes = summary.tools_bytes,
        messages_bytes = summary.messages_bytes,
        blocks = summary.blocks,
        hit = summary.hit,
        miss = summary.miss,
        fired = summary.fired,
        small = summary.small,
        marker = summary.marker,
        exempt = summary.exempt,
        stale = summary.stale,
        stale_hit = summary.stale_hit,
        stale_miss = summary.stale_miss,
        before = summary.before,
        after = summary.after,
        tokens_before = summary.tokens_before,
        tokens_after = summary.tokens_after,
        took_ms = summary.took_ms,
        "compress summary"
    );
    Rewrite {
        body: out,
        tokens_saved: summary.tokens_before.saturating_sub(summary.tokens_after),
    }
}

/// Tokenise a whole request body with the shared engine's tokenizer. This
/// is the denominator the summary line lacks (`tokens_before` only covers
/// judged blocks). Costs ~0.15 ms/KB, so callers run it off the request
/// path and only while the summary is being collected.
pub fn count_body_tokens(body: &[u8]) -> Option<usize> {
    // Only the tokenizer is used, which every store's engine shares.
    let shared = shared_engine(None)?;
    let text = std::str::from_utf8(body).ok()?;
    Some(shared.engine.count_tokens(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_compress_per_provider() {
        // Anthropic
        assert!(should_compress("/v1/messages", Provider::Anthropic));
        assert!(should_compress(
            "/v1/messages?beta=true",
            Provider::Anthropic
        ));
        assert!(!should_compress(
            "/v1/messages/count_tokens",
            Provider::Anthropic
        ));

        // OpenAI
        assert!(should_compress("/v1/chat/completions", Provider::OpenAI));
        assert!(should_compress(
            "/v1/chat/completions?stream=true",
            Provider::OpenAI
        ));
        assert!(!should_compress(
            "/v1/chat/completions/messages",
            Provider::OpenAI
        ));

        // Gemini — only :generateContent and :streamGenerateContent
        assert!(should_compress(
            "/v1beta/models/gemini-2.5-flash:generateContent",
            Provider::Gemini
        ));
        assert!(should_compress(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
            Provider::Gemini
        ));
        // countTokens and other non-chat endpoints excluded
        assert!(!should_compress(
            "/v1beta/models/gemini-2.5-flash:countTokens",
            Provider::Gemini
        ));
        assert!(!should_compress(
            "/v1beta/models/gemini-2.5-flash:embedContent",
            Provider::Gemini
        ));

        // The Responses body is not the messages body; compressing it would
        // corrupt requests. Deliberately out of scope for stage 1.
        assert!(!should_compress("/v1/responses", Provider::Codex));
    }

    #[test]
    fn marker_detection() {
        assert!(has_retrieve_marker(
            "[408 items compressed to 312. Retrieve more: hash=365700af5c32b04c0a4b0443]"
        ));
        assert!(has_retrieve_marker(
            "Call mur_retrieve with hash=\"e5f97460c423350e9d59d79e\" for the full result."
        ));
        // short hex after hash= is not a marker (e.g. a URL param)
        assert!(!has_retrieve_marker("GET /commit?hash=deadbeef done"));
        assert!(!has_retrieve_marker("no marker here"));
        // hash= at end of string must not panic
        assert!(!has_retrieve_marker("trailing hash="));
    }

    use mur_compress::{CompressConfig, CompressEngine};
    use serde_json::{Value, json};

    fn test_engine() -> (tempfile::TempDir, CompressEngine) {
        let dir = tempfile::tempdir().unwrap();
        let engine =
            CompressEngine::new(dir.path().join("store"), CompressConfig::default()).unwrap();
        (dir, engine)
    }

    /// Log-shaped text large enough that auto_compress reliably fires.
    fn fat_log() -> String {
        (0..1500)
            .map(|i| {
                format!(
                    "2026-07-03 12:{:02}:{:02} INFO worker-{}: request {} completed in {}ms status OK",
                    (i / 60) % 60, i % 60, i % 8, 100_000 + i, 10 + (i % 90)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn body_with_tool_result(content: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-5",
            "max_tokens": 16,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "bash", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": false,
                     "cache_control": {"type": "ephemeral"},
                     "content": content}
                ]}
            ]
        }))
        .unwrap()
    }

    fn body_with_named_tool_result(name: &str, input: Value, content: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-5",
            "max_tokens": 16,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": name, "input": input}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": content}
                ]}
            ]
        }))
        .unwrap()
    }

    /// Claude Code resends the whole transcript every turn, so the same
    /// tool_result text arrives at the gateway turn after turn. The second
    /// pass over an identical body must come entirely from the memo and
    /// produce byte-identical output (stable under prefix caching).
    #[test]
    fn second_identical_body_is_served_from_memo() {
        let (_dir, engine) = test_engine();
        let memo = Memo::new(64);
        let body = body_with_tool_result(json!(fat_log()));

        let mut s1 = Summary::default();
        let out1 = rewrite_anthropic_with(&engine, 800, &memo, &mut s1, &body).unwrap();
        assert_eq!((s1.blocks, s1.miss, s1.hit, s1.fired), (1, 1, 0, 1));
        assert!(s1.tokens_before > 800 && s1.tokens_after < s1.tokens_before);

        let mut s2 = Summary::default();
        let out2 = rewrite_anthropic_with(&engine, 800, &memo, &mut s2, &body).unwrap();
        assert_eq!((s2.blocks, s2.miss, s2.hit, s2.fired), (1, 0, 1, 1));
        // A replayed verdict still reports the same token tally.
        assert_eq!(
            (s2.tokens_before, s2.tokens_after),
            (s1.tokens_before, s1.tokens_after)
        );
        assert_eq!(out1, out2);
    }

    /// A merge conflict prints two marker columns, so "ours" lines start with
    /// a space. mur-compress before v2.114.0 dropped them as "unchanged lines",
    /// hiding one whole side of the conflict from the model.
    #[test]
    fn conflict_diff_keeps_both_sides() {
        let (_dir, engine) = test_engine();
        let memo = Memo::new(64);
        let side = |mark: &str, who: &str| -> Vec<String> {
            (0..40)
                .map(|i| format!("{mark}    let {who}_{i} = compute_{who}({i});"))
                .collect()
        };
        let context = |from: usize| -> Vec<String> {
            (from..from + 100)
                .map(|i| format!("      shared_call_number({i});"))
                .collect()
        };
        let (ours, theirs) = (side(" +", "ours"), side("+ ", "theirs"));
        let mut lines: Vec<String> = [
            "diff --cc src/lib.rs",
            "index 1111111,2222222..0000000",
            "--- a/src/lib.rs",
            "+++ b/src/lib.rs",
            "@@@ -1,240 -1,240 +1,283 @@@",
        ]
        .map(String::from)
        .to_vec();
        lines.extend(context(0));
        lines.push("++<<<<<<< HEAD".into());
        lines.extend(ours.clone());
        lines.push("++=======".into());
        lines.extend(theirs.clone());
        lines.push("++>>>>>>> main".into());
        lines.extend(context(100));

        let body = body_with_tool_result(json!(lines.join("\n")));
        let mut s = Summary::default();
        let out = rewrite_anthropic_with(&engine, 800, &memo, &mut s, &body)
            .expect("the diff is large enough to be compressed");
        let out: Value = serde_json::from_slice(&out).unwrap();
        let text = extract_tool_result_text(&out["messages"][1]["content"][0]["content"]).unwrap();
        let shown: std::collections::HashSet<&str> = text.lines().collect();
        let missing: Vec<&String> = ours
            .iter()
            .chain(&theirs)
            .filter(|l| !shown.contains(l.as_str()))
            .collect();
        assert!(missing.is_empty(), "changed lines dropped: {missing:?}");
    }

    /// "Leave it alone" is a result too. Without a negative entry every
    /// under-threshold block would be re-tokenised on every turn.
    #[test]
    fn negative_outcome_is_memoised() {
        let (_dir, engine) = test_engine();
        let memo = Memo::new(64);
        // 2000 bytes (clears the byte pre-gate) but only ~400 tokens.
        let body = body_with_tool_result(json!("word ".repeat(400)));

        let mut s1 = Summary::default();
        assert!(rewrite_anthropic_with(&engine, 800, &memo, &mut s1, &body).is_none());
        assert_eq!((s1.miss, s1.hit, s1.fired), (1, 0, 0));

        let mut s2 = Summary::default();
        assert!(rewrite_anthropic_with(&engine, 800, &memo, &mut s2, &body).is_none());
        assert_eq!((s2.miss, s2.hit, s2.fired), (0, 1, 0));
    }

    /// A BPE never yields more tokens than bytes, so a block with fewer
    /// bytes than `min_tokens` can be skipped without touching the
    /// tokenizer or the memo.
    #[test]
    fn tiny_blocks_skip_tokenizer_and_memo() {
        let (_dir, engine) = test_engine();
        let memo = Memo::new(64);
        let body = body_with_tool_result(json!("short output"));
        let mut s = Summary::default();
        assert!(rewrite_anthropic_with(&engine, 800, &memo, &mut s, &body).is_none());
        assert_eq!((s.blocks, s.small, s.miss, s.hit), (1, 1, 0, 0));
    }

    /// Already-compressed blocks are counted so the summary can show when
    /// an upstream layer (mur's MCP) has done the work already.
    #[test]
    fn marker_blocks_are_counted_not_memoised() {
        let (_dir, engine) = test_engine();
        let memo = Memo::new(64);
        let text = format!(
            "{}\n[408 items compressed. Retrieve more: hash=365700af5c32b04c0a4b0443]",
            "x".repeat(2000)
        );
        let body = body_with_tool_result(json!(text));
        let mut s = Summary::default();
        assert!(rewrite_anthropic_with(&engine, 800, &memo, &mut s, &body).is_none());
        assert_eq!((s.blocks, s.marker, s.miss, s.hit), (1, 1, 0, 0));
    }

    /// Exempt (Read / retrieve) blocks never reach the memo either.
    #[test]
    fn exempt_blocks_are_counted() {
        let (_dir, engine) = test_engine();
        let memo = Memo::new(64);
        let body =
            body_with_named_tool_result("Read", json!({"file_path": "/x.log"}), json!(fat_log()));
        let mut s = Summary::default();
        assert!(rewrite_anthropic_with(&engine, 800, &memo, &mut s, &body).is_none());
        assert_eq!((s.exempt, s.blocks, s.miss), (1, 0, 0));
    }

    /// The memo is only valid for the engine it was built beside. Any
    /// setting that can change an output must change the fingerprint, so
    /// a config edit rebuilds engine + memo together instead of serving
    /// stale verdicts.
    #[test]
    fn fingerprint_tracks_every_output_affecting_setting() {
        let a = CompressConfig::default();
        assert_eq!(config_fingerprint(&a), config_fingerprint(&a.clone()));

        let mut b = a.clone();
        b.bloat_threshold = 0.5;
        assert_ne!(config_fingerprint(&a), config_fingerprint(&b));

        let mut c = a.clone();
        c.auto.min_tokens = 1200;
        assert_ne!(config_fingerprint(&a), config_fingerprint(&c));
    }

    /// A file read and a retrieval are the model asking to SEE the bytes.
    /// Compressing them hands back a stub; compressing a retrieval re-archives
    /// the original under a new hash, so every retrieval loops forever.
    #[test]
    fn never_compresses_reads_or_retrievals() {
        let (_dir, engine) = test_engine();
        for (name, input) in [
            ("Read", json!({"file_path": "/x.log"})),
            ("mcp__mur__mur_retrieve", json!({"hash": "abc"})),
            ("Bash", json!({"command": "mur retrieve abc"})),
            (
                "Bash",
                json!({"command": "/Users/x/.local/bin/mur retrieve abc | cat"}),
            ),
        ] {
            let body = body_with_named_tool_result(name, input.clone(), json!(fat_log()));
            assert!(
                rewrite_tool_results_anthropic(&engine, 800, &body).is_none(),
                "{name} {input} must pass through"
            );
        }
        // Negative control: an ordinary Bash output still compresses.
        let body =
            body_with_named_tool_result("Bash", json!({"command": "cat x.log"}), json!(fat_log()));
        assert!(rewrite_tool_results_anthropic(&engine, 800, &body).is_some());
    }

    /// The MUR agent runtime's own file reader is `read_file` (input key
    /// `path`), not Claude Code's `Read` (`file_path`). Both are the model
    /// asking to SEE the bytes; neither may be offloaded to a hash stub —
    /// that is the "murmur can't read a file over ~30 lines" bug.
    #[test]
    fn never_compresses_runtime_read_file() {
        let (_dir, engine) = test_engine();
        for name in ["read_file", "mcp__fs__read_file"] {
            let body = body_with_named_tool_result(
                name,
                json!({"path": "/x.log", "offset": 1, "limit": 400}),
                json!(fat_log()),
            );
            assert!(
                rewrite_tool_results_anthropic(&engine, 800, &body).is_none(),
                "{name} must pass through verbatim"
            );
        }
    }

    /// A superseded `read_file` (same `path` read again later) collapses to
    /// a skeleton exactly like a superseded `Read` — the stale-pass must
    /// recognise the runtime's `path` key, not only Claude Code's `file_path`.
    #[test]
    fn superseded_runtime_read_file_collapses_like_read() {
        let (_dir, engine) = test_engine();
        let original = "fn main() {}\n".repeat(5);
        let mut messages = Vec::new();
        for (id, text) in [
            ("toolu_rf1", original.as_str()),
            ("toolu_rf2", "fn main() { x }\n"),
        ] {
            messages.push(json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": "read_file", "input": {"path": "src/main.rs"}}
            ]}));
            messages.push(json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": id, "content": text}
            ]}));
        }
        let mut root = json!({"messages": messages});
        assert!(
            collapse_stale_tool_results_anthropic(
                &engine,
                &Memo::new(1),
                &mut Summary::default(),
                &mut root
            ),
            "the earlier read_file of the same path is stale and must collapse"
        );
        let first = root["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert_ne!(first, original, "stale view replaced");
        let last = root["messages"][3]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert_eq!(last, "fn main() { x }\n", "latest view untouched");
    }

    /// Two slices of one file are two views: reading lines 101-200 does not
    /// make lines 1-100 stale. Collapsing the earlier slice is what sent the
    /// model back to re-read lines it had already seen, slice after slice.
    #[test]
    fn sliced_reads_of_the_same_path_are_different_views() {
        let (_dir, engine) = test_engine();
        let head = "fn a() {}\n".repeat(5);
        let tail = "fn b() {}\n".repeat(5);
        let mut messages = Vec::new();
        for (id, offset, text) in [
            ("toolu_s1", 1, head.as_str()),
            ("toolu_s2", 101, tail.as_str()),
        ] {
            messages.push(json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": "read_file",
                 "input": {"path": "src/main.rs", "offset": offset, "limit": 100}}
            ]}));
            messages.push(json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": id, "content": text}
            ]}));
        }
        let mut root = json!({"messages": messages});
        assert!(
            !collapse_stale_tool_results_anthropic(
                &engine,
                &Memo::new(1),
                &mut Summary::default(),
                &mut root
            ),
            "a different slice of the same file is not a superseding read"
        );
        let first = root["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert_eq!(first, head, "earlier slice kept verbatim");
        let second = root["messages"][3]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert_eq!(second, tail);
    }

    /// The same slice read again is the same view, whatever order the model
    /// wrote the input keys in: the earlier copy is stale.
    #[test]
    fn same_slice_read_twice_collapses_the_earlier() {
        let (_dir, engine) = test_engine();
        let original = "fn a() {}\n".repeat(5);
        let mut messages = Vec::new();
        for (id, input, text) in [
            (
                "toolu_r1",
                json!({"offset": 1, "limit": 100, "path": "src/main.rs"}),
                original.as_str(),
            ),
            (
                "toolu_r2",
                json!({"path": "src/main.rs", "limit": 100, "offset": 1}),
                "fn a() { x }\n",
            ),
        ] {
            messages.push(json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": "read_file", "input": input}
            ]}));
            messages.push(json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": id, "content": text}
            ]}));
        }
        let mut root = json!({"messages": messages});
        assert!(collapse_stale_tool_results_anthropic(
            &engine,
            &Memo::new(1),
            &mut Summary::default(),
            &mut root
        ));
        let first = root["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(
            first.contains("superseded"),
            "same view read again: {first}"
        );
        let second = root["messages"][3]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert_eq!(second, "fn a() { x }\n", "latest view untouched");
    }

    /// An edit of the file supersedes every slice of it, as before.
    #[test]
    fn sliced_read_followed_by_edit_of_same_path_is_superseded() {
        let (_dir, engine) = test_engine();
        let original = "fn a() {}\n".repeat(5);
        let mut root = json!({"messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_s1", "name": "read_file",
                 "input": {"path": "src/main.rs", "offset": 1, "limit": 100}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_s1", "content": original}
            ]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_e1", "name": "Edit",
                 "input": {"file_path": "src/main.rs", "old_string": "a", "new_string": "b"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_e1", "content": "edited 1 line"}
            ]},
        ]});
        assert!(collapse_stale_tool_results_anthropic(
            &engine,
            &Memo::new(1),
            &mut Summary::default(),
            &mut root
        ));
        let first = root["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(first.contains("superseded"), "edited later: {first}");
        let second = root["messages"][3]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert_eq!(second, "edited 1 line");
    }

    #[test]
    fn compresses_fat_string_tool_result_and_preserves_siblings() {
        let (_dir, engine) = test_engine();
        let body = body_with_tool_result(json!(fat_log()));
        let out = rewrite_tool_results_anthropic(&engine, 800, &body).expect("should fire");
        assert!(out.len() < body.len(), "rewritten body must be smaller");

        let v: Value = serde_json::from_slice(&out).unwrap();
        let block = &v["messages"][1]["content"][0];
        assert_eq!(block["tool_use_id"], "toolu_1");
        assert_eq!(block["is_error"], false);
        assert_eq!(block["cache_control"]["type"], "ephemeral");
        let text = block["content"].as_str().unwrap();
        assert!(
            has_retrieve_marker(text),
            "compressed text carries a marker"
        );
        assert!(text.contains("mur_retrieve"), "retrieval note appended");
    }

    #[test]
    fn compresses_array_form_text_blocks_only() {
        let (_dir, engine) = test_engine();
        let body = body_with_tool_result(json!([
            {"type": "text", "text": fat_log()},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
        ]));
        let out = rewrite_tool_results_anthropic(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();
        let items = v["messages"][1]["content"][0]["content"]
            .as_array()
            .unwrap();
        assert!(has_retrieve_marker(items[0]["text"].as_str().unwrap()));
        assert_eq!(items[1]["type"], "image", "non-text sibling untouched");
        assert_eq!(items[1]["source"]["data"], "AAAA");
    }

    #[test]
    fn small_blocks_and_markers_are_skipped() {
        let (_dir, engine) = test_engine();
        // Small block: under min_tokens → no rewrite at all.
        let body = body_with_tool_result(json!("short output"));
        assert!(rewrite_tool_results_anthropic(&engine, 800, &body).is_none());

        // Already-marked block, padded fat so the size gate alone can't save it.
        let marked = format!(
            "{}\n[1500 lines compressed. Retrieve more: hash=0123456789abcdef0123]",
            fat_log()
        );
        let body = body_with_tool_result(json!(marked));
        assert!(rewrite_tool_results_anthropic(&engine, 800, &body).is_none());
    }

    #[test]
    fn idempotent_second_pass_is_noop() {
        let (_dir, engine) = test_engine();
        let body = body_with_tool_result(json!(fat_log()));
        let once = rewrite_tool_results_anthropic(&engine, 800, &body).expect("first pass fires");
        assert!(
            rewrite_tool_results_anthropic(&engine, 800, &once).is_none(),
            "second pass must not double-compress"
        );
    }

    /// A Read/Edit/Write `tool_use` block paired with a text `tool_result`.
    fn tool_use_and_result(id: &str, name: &str, file_path: &str, result_text: &str) -> Value {
        json!([
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": name, "input": {"file_path": file_path}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": id, "content": result_text}
            ]}
        ])
    }

    #[test]
    fn superseded_read_collapses_and_stays_retrievable() {
        let (_dir, engine) = test_engine();
        let original = "fn main() {}\n".repeat(5);
        let mut messages = Vec::new();
        messages.extend(
            tool_use_and_result("toolu_read1", "Read", "src/main.rs", &original)
                .as_array()
                .unwrap()
                .clone(),
        );
        messages.extend(
            tool_use_and_result(
                "toolu_read2",
                "Read",
                "src/main.rs",
                "fn main() { changed(); }",
            )
            .as_array()
            .unwrap()
            .clone(),
        );
        let body =
            serde_json::to_vec(&json!({"messages": messages, "model": "x", "max_tokens": 16}))
                .unwrap();

        let out = rewrite_tool_results_anthropic(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();

        let first = v["messages"][1]["content"][0]["content"].as_str().unwrap();
        assert!(first.contains("superseded"));
        assert!(first.contains("src/main.rs"));
        assert!(has_retrieve_marker(first), "original stays retrievable");

        // The later (most recent) read of the same path is untouched.
        let second = v["messages"][3]["content"][0]["content"].as_str().unwrap();
        assert_eq!(second, "fn main() { changed(); }");
    }

    #[test]
    fn superseded_read_of_recognized_language_inlines_a_skeleton() {
        let (_dir, engine) = test_engine();
        let original = "fn add(a: i32, b: i32) -> i32 {\n    let sum = a + b;\n    sum\n}\n\nstruct Point { x: i32 }\n";
        let mut messages = Vec::new();
        messages.extend(
            tool_use_and_result("toolu_r1", "Read", "src/math.rs", original)
                .as_array()
                .unwrap()
                .clone(),
        );
        messages.extend(
            tool_use_and_result(
                "toolu_r2",
                "Read",
                "src/math.rs",
                "fn add(a: i32, b: i32) -> i32 { a + b }",
            )
            .as_array()
            .unwrap()
            .clone(),
        );
        let body =
            serde_json::to_vec(&json!({"messages": messages, "model": "x", "max_tokens": 16}))
                .unwrap();

        let out = rewrite_tool_results_anthropic(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();
        let first = v["messages"][1]["content"][0]["content"].as_str().unwrap();
        assert!(first.contains("superseded"));
        // Skeleton kept the signature and struct, elided the body.
        assert!(first.contains("fn add(a: i32, b: i32) -> i32"));
        assert!(first.contains("struct Point { x: i32 }"));
        assert!(!first.contains("let sum = a + b;"));
        assert!(has_retrieve_marker(first));
    }

    #[test]
    fn read_followed_by_edit_of_same_path_is_superseded() {
        let (_dir, engine) = test_engine();
        let original = "line one\nline two\n".repeat(10);
        let mut messages = Vec::new();
        messages.extend(
            tool_use_and_result("toolu_read", "Read", "src/lib.rs", &original)
                .as_array()
                .unwrap()
                .clone(),
        );
        messages.extend(
            tool_use_and_result("toolu_edit", "Edit", "src/lib.rs", "edited 1 line")
                .as_array()
                .unwrap()
                .clone(),
        );
        let body =
            serde_json::to_vec(&json!({"messages": messages, "model": "x", "max_tokens": 16}))
                .unwrap();

        let out = rewrite_tool_results_anthropic(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();
        let first = v["messages"][1]["content"][0]["content"].as_str().unwrap();
        assert!(first.contains("superseded"));
        // The edit's own (small) result is left alone entirely.
        let second = v["messages"][3]["content"][0]["content"].as_str().unwrap();
        assert_eq!(second, "edited 1 line");
    }

    #[test]
    fn most_recent_read_of_a_path_is_never_collapsed() {
        let (_dir, engine) = test_engine();
        let only = "just one read, nothing supersedes it".repeat(5);
        let body = serde_json::to_vec(&json!({
            "messages": tool_use_and_result("toolu_only", "Read", "src/only.rs", &only),
            "model": "x",
            "max_tokens": 16,
        }))
        .unwrap();
        let out = rewrite_tool_results_anthropic(&engine, 800, &body);
        // No supersession possible (nothing later touches the path) and the
        // text is under the min_tokens gate, so nothing should fire.
        assert!(out.is_none());
    }

    #[test]
    fn exact_duplicate_tool_result_collapses_to_last_occurrence() {
        let (_dir, engine) = test_engine();
        let repeated_output = "cargo test\n".to_string() + &"test result: ok\n".repeat(50);
        let body = serde_json::to_vec(&json!({
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_a", "name": "bash", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_a", "content": repeated_output}
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_b", "name": "bash", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_b", "content": repeated_output}
                ]},
            ],
            "model": "x",
            "max_tokens": 16,
        }))
        .unwrap();

        let out = rewrite_tool_results_anthropic(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();
        let first = v["messages"][1]["content"][0]["content"].as_str().unwrap();
        assert!(first.contains("identical to a later tool result"));
        let second = v["messages"][3]["content"][0]["content"].as_str().unwrap();
        assert_eq!(second, repeated_output, "last occurrence kept in full");
    }

    #[test]
    fn composition_covers_anthropic_openai_and_gemini_shapes() {
        let mut s = Summary::default();
        let anthropic = json!({
            "model": "claude-test-1",
            "system": [{"type": "text", "text": "x".repeat(300)}],
            "tools": [{"name": "t", "description": "d".repeat(200), "input_schema": {}}],
            "messages": [{"role": "user", "content": "hi"}]
        });
        note_composition(&anthropic, &mut s);
        assert_eq!(s.model, "claude-test-1");
        assert!(s.system_bytes > 300 && s.tools_bytes > 200 && s.messages_bytes > 10);
        assert!(s.system_bytes + s.tools_bytes + s.messages_bytes < anthropic.to_string().len());

        let mut s = Summary::default();
        let openai = json!({
            "messages": [
                {"role": "system", "content": "s".repeat(100)},
                {"role": "user", "content": "hi"}
            ]
        });
        note_composition(&openai, &mut s);
        assert!(s.system_bytes > 100 && s.system_bytes < s.messages_bytes);
        assert_eq!(s.tools_bytes, 0);

        let mut s = Summary::default();
        let gemini = json!({
            "systemInstruction": {"parts": [{"text": "g".repeat(50)}]},
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
        });
        note_composition(&gemini, &mut s);
        assert!(s.model.is_empty());
        assert!(s.system_bytes > 50 && s.messages_bytes > 10);
    }

    #[test]
    fn stale_stub_is_served_from_memo_on_the_next_turn() {
        let (_dir, engine) = test_engine();
        let memo = Memo::new(64);
        let mut messages = Vec::new();
        for (id, text) in [
            ("toolu_r1", "struct Foo { x: i32 }\n".repeat(5)),
            ("toolu_r2", "struct Foo { x: i32, y: i32 }".to_string()),
        ] {
            messages.extend(
                tool_use_and_result(id, "Read", "src/foo.rs", &text)
                    .as_array()
                    .unwrap()
                    .clone(),
            );
        }
        let body =
            serde_json::to_vec(&json!({"messages": messages, "model": "x", "max_tokens": 16}))
                .unwrap();

        let mut s1 = Summary::default();
        let out1 = rewrite_anthropic_with(&engine, 800, &memo, &mut s1, &body).unwrap();
        assert!(s1.stale);
        assert_eq!((s1.stale_miss, s1.stale_hit), (1, 0));

        // Claude Code resends the same transcript next turn: no archive, no
        // skeletonize, byte-identical output.
        let mut s2 = Summary::default();
        let out2 = rewrite_anthropic_with(&engine, 800, &memo, &mut s2, &body).unwrap();
        assert_eq!((s2.stale_miss, s2.stale_hit), (0, 1));
        assert_eq!(out1, out2);
    }

    #[test]
    fn collapse_pass_is_idempotent_and_prefix_stable() {
        let (_dir, engine) = test_engine();
        let original = "struct Foo { x: i32 }\n".repeat(5);
        let mut messages = Vec::new();
        messages.extend(
            tool_use_and_result("toolu_r1", "Read", "src/foo.rs", &original)
                .as_array()
                .unwrap()
                .clone(),
        );
        messages.extend(
            tool_use_and_result(
                "toolu_r2",
                "Read",
                "src/foo.rs",
                "struct Foo { x: i32, y: i32 }",
            )
            .as_array()
            .unwrap()
            .clone(),
        );
        let body =
            serde_json::to_vec(&json!({"messages": messages, "model": "x", "max_tokens": 16}))
                .unwrap();

        let once = rewrite_tool_results_anthropic(&engine, 800, &body).expect("first pass fires");
        // Second pass on the same input is a pure function of the transcript:
        // identical bytes out, every time (prefix-cache safe).
        let twice = rewrite_tool_results_anthropic(&engine, 800, &once);
        assert!(
            twice.is_none() || twice.unwrap() == once,
            "re-collapsing an already-collapsed transcript must be a no-op"
        );
    }

    #[test]
    fn mixed_content_tool_result_is_never_collapsed_for_supersession() {
        let (_dir, engine) = test_engine();
        // Read result with an image sibling: extract_tool_result_text bails
        // out (None), so this must never be touched even though a later Read
        // of the same path exists.
        let mut messages = Vec::new();
        messages.push(json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": "toolu_img", "name": "Read", "input": {"file_path": "img.rs"}}
        ]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_img", "content": [
                {"type": "text", "text": "some code"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]}
        ]}));
        messages.extend(
            tool_use_and_result("toolu_img2", "Read", "img.rs", "later read")
                .as_array()
                .unwrap()
                .clone(),
        );
        let body =
            serde_json::to_vec(&json!({"messages": messages, "model": "x", "max_tokens": 16}))
                .unwrap();
        let out = rewrite_tool_results_anthropic(&engine, 800, &body);
        if let Some(out) = out {
            let v: Value = serde_json::from_slice(&out).unwrap();
            let items = v["messages"][1]["content"][0]["content"]
                .as_array()
                .unwrap();
            assert_eq!(
                items[0]["text"], "some code",
                "mixed-content read left intact"
            );
            assert_eq!(items[1]["type"], "image");
        }
    }

    #[test]
    fn malformed_or_foreign_bodies_pass_through() {
        let (_dir, engine) = test_engine();
        assert!(rewrite_tool_results_anthropic(&engine, 800, b"not json {").is_none());
        assert!(
            rewrite_tool_results_anthropic(&engine, 800, br#"{"no_messages": true}"#).is_none()
        );
        // string-content user message (no tool_result) untouched
        let plain = serde_json::to_vec(&json!({
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .unwrap();
        assert!(rewrite_tool_results_anthropic(&engine, 800, &plain).is_none());
    }

    // ── Gemini extractor tests ──────────────────────────────────────────

    fn body_with_gemini_function_response(response: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"name": "bash", "args": {}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "bash", "response": response}}
                ]}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn gemini_compresses_object_result() {
        let (_dir, engine) = test_engine();
        let body = body_with_gemini_function_response(json!({"result": fat_log()}));
        let out = rewrite_tool_results_gemini(&engine, 800, &body).expect("should fire");
        assert!(out.len() < body.len(), "rewritten body must be smaller");

        let v: Value = serde_json::from_slice(&out).unwrap();
        let fr = &v["contents"][1]["parts"][0]["functionResponse"];
        assert_eq!(fr["name"], "bash");
        assert!(has_retrieve_marker(
            fr["response"]["result"].as_str().unwrap()
        ));
    }

    #[test]
    fn gemini_compresses_string_response() {
        let (_dir, engine) = test_engine();
        let body = body_with_gemini_function_response(json!(fat_log()));
        let out = rewrite_tool_results_gemini(&engine, 800, &body).expect("should fire");
        assert!(out.len() < body.len());

        let v: Value = serde_json::from_slice(&out).unwrap();
        let fr = &v["contents"][1]["parts"][0]["functionResponse"];
        assert_eq!(fr["name"], "bash");
        assert!(has_retrieve_marker(fr["response"].as_str().unwrap()));
    }

    #[test]
    fn gemini_skips_small_blocks() {
        let (_dir, engine) = test_engine();
        let body = body_with_gemini_function_response(json!({"result": "short"}));
        assert!(rewrite_tool_results_gemini(&engine, 800, &body).is_none());
    }

    #[test]
    fn gemini_idempotent_second_pass_is_noop() {
        let (_dir, engine) = test_engine();
        let body = body_with_gemini_function_response(json!({"result": fat_log()}));
        let once = rewrite_tool_results_gemini(&engine, 800, &body).expect("first pass fires");
        assert!(
            rewrite_tool_results_gemini(&engine, 800, &once).is_none(),
            "second pass must not double-compress"
        );
    }

    #[test]
    fn gemini_mixed_parts_survive_compression() {
        let (_dir, engine) = test_engine();
        // A functionResponse alongside a non-functionResponse part —
        // only the functionResponse text is compressed; sibling survives.
        let body = serde_json::to_vec(&json!({
            "contents": [
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "bash", "response": {"result": fat_log()}}},
                    {"inlineData": {"mimeType": "image/png", "data": "AAAA"}}
                ]}
            ]
        }))
        .unwrap();
        let out = rewrite_tool_results_gemini(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();
        let parts = v["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        // First part: functionResponse.response.result was compressed.
        assert!(has_retrieve_marker(
            parts[0]["functionResponse"]["response"]["result"]
                .as_str()
                .unwrap()
        ));
        // Second part: non-functionResponse sibling untouched.
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[1]["inlineData"]["data"], "AAAA");
    }

    #[test]
    fn gemini_skips_non_function_response_parts() {
        let (_dir, engine) = test_engine();
        // A body with no functionResponse — text parts only — should pass through.
        let body = serde_json::to_vec(&json!({
            "contents": [
                {"role": "user", "parts": [
                    {"text": fat_log()},
                    {"inlineData": {"mimeType": "image/png", "data": "AAAA"}}
                ]}
            ]
        }))
        .unwrap();
        assert!(rewrite_tool_results_gemini(&engine, 800, &body).is_none());
    }

    // ── OpenAI extractor tests ──────────────────────────────────────────

    fn body_with_openai_tool_result(content: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": content}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn openai_compresses_string_tool_content() {
        let (_dir, engine) = test_engine();
        let body = body_with_openai_tool_result(json!(fat_log()));
        let out = rewrite_tool_results_openai(&engine, 800, &body).expect("should fire");
        assert!(out.len() < body.len(), "rewritten body must be smaller");

        let v: Value = serde_json::from_slice(&out).unwrap();
        let tool_msg = &v["messages"][1];
        assert_eq!(tool_msg["tool_call_id"], "call_1");
        assert!(has_retrieve_marker(tool_msg["content"].as_str().unwrap()));
    }

    #[test]
    fn openai_skips_small_blocks() {
        let (_dir, engine) = test_engine();
        let body = body_with_openai_tool_result(json!("short output"));
        assert!(rewrite_tool_results_openai(&engine, 800, &body).is_none());
    }

    #[test]
    fn openai_idempotent_second_pass_is_noop() {
        let (_dir, engine) = test_engine();
        let body = body_with_openai_tool_result(json!(fat_log()));
        let once = rewrite_tool_results_openai(&engine, 800, &body).expect("first pass fires");
        assert!(
            rewrite_tool_results_openai(&engine, 800, &once).is_none(),
            "second pass must not double-compress"
        );
    }

    #[test]
    fn openai_skips_non_tool_roles() {
        let (_dir, engine) = test_engine();
        // A body with no role=tool messages — should pass through.
        let body = serde_json::to_vec(&json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "system", "content": fat_log()},
                {"role": "user", "content": fat_log()},
                {"role": "assistant", "content": fat_log()}
            ]
        }))
        .unwrap();
        assert!(rewrite_tool_results_openai(&engine, 800, &body).is_none());
    }

    #[test]
    fn openai_array_form_text_blocks() {
        let (_dir, engine) = test_engine();
        let body = body_with_openai_tool_result(json!([
            {"type": "text", "text": fat_log()},
            {"type": "image_url", "image_url": {"url": "https://example.com/img.png"}}
        ]));
        let out = rewrite_tool_results_openai(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();
        let content = &v["messages"][1]["content"];
        let items = content.as_array().unwrap();
        assert!(has_retrieve_marker(items[0]["text"].as_str().unwrap()));
        // Non-text sibling must survive unchanged.
        assert_eq!(items[1]["type"], "image_url");
        assert_eq!(items[1]["image_url"]["url"], "https://example.com/img.png");
    }

    #[test]
    fn openai_superseded_read_collapses_by_tool_call_id() {
        let (_dir, engine) = test_engine();
        let original = "def foo():\n    pass\n".repeat(10);
        let body = serde_json::to_vec(&json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {
                        "name": "Read", "arguments": "{\"file_path\": \"src/foo.py\"}"
                    }}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": original},
                {"role": "assistant", "tool_calls": [
                    {"id": "call_2", "type": "function", "function": {
                        "name": "Read", "arguments": "{\"file_path\": \"src/foo.py\"}"
                    }}
                ]},
                {"role": "tool", "tool_call_id": "call_2", "content": "def foo():\n    return 1\n"},
            ],
        }))
        .unwrap();

        let out = rewrite_tool_results_openai(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();
        let first = v["messages"][1]["content"].as_str().unwrap();
        assert!(first.contains("superseded"));
        assert!(first.contains("src/foo.py"));
        assert!(has_retrieve_marker(first));
        let second = v["messages"][3]["content"].as_str().unwrap();
        assert_eq!(second, "def foo():\n    return 1\n");
    }

    #[test]
    fn openai_sliced_reads_are_different_views() {
        let (_dir, engine) = test_engine();
        let head = "def a():\n    pass\n".repeat(5);
        let tail = "def b():\n    pass\n".repeat(5);
        let mut root = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {
                        "name": "Read",
                        "arguments": "{\"file_path\": \"src/foo.py\", \"offset\": 1, \"limit\": 50}"
                    }}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": head},
                {"role": "assistant", "tool_calls": [
                    {"id": "call_2", "type": "function", "function": {
                        "name": "Read",
                        "arguments": "{\"file_path\": \"src/foo.py\", \"offset\": 51, \"limit\": 50}"
                    }}
                ]},
                {"role": "tool", "tool_call_id": "call_2", "content": tail},
            ],
        });
        assert!(
            !collapse_stale_tool_results_openai(
                &engine,
                &Memo::new(1),
                &mut Summary::default(),
                &mut root
            ),
            "a different slice of the same file is not a superseding read"
        );
        assert_eq!(root["messages"][1]["content"].as_str().unwrap(), head);
        assert_eq!(root["messages"][3]["content"].as_str().unwrap(), tail);
    }

    #[test]
    fn openai_exact_duplicate_collapses_to_last() {
        let (_dir, engine) = test_engine();
        let repeated = "npm test\n".to_string() + &"PASS\n".repeat(50);
        let body = serde_json::to_vec(&json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": repeated},
                {"role": "assistant", "tool_calls": [
                    {"id": "call_2", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_2", "content": repeated},
            ],
        }))
        .unwrap();
        let out = rewrite_tool_results_openai(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert!(
            v["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("identical to a later tool result")
        );
        assert_eq!(v["messages"][3]["content"].as_str().unwrap(), repeated);
    }

    #[test]
    fn gemini_superseded_read_collapses_fifo_by_name() {
        let (_dir, engine) = test_engine();
        let original = "class Foo:\n    pass\n".repeat(10);
        let body = serde_json::to_vec(&json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"name": "Read", "args": {"file_path": "src/foo.py"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "Read", "response": {"result": original}}}
                ]},
                {"role": "model", "parts": [
                    {"functionCall": {"name": "Read", "args": {"file_path": "src/foo.py"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "Read", "response": {"result": "class Foo:\n    x = 1\n"}}}
                ]},
            ]
        }))
        .unwrap();

        let out = rewrite_tool_results_gemini(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();
        let first = v["contents"][1]["parts"][0]["functionResponse"]["response"]["result"]
            .as_str()
            .unwrap();
        assert!(first.contains("superseded"));
        assert!(first.contains("src/foo.py"));
        assert!(has_retrieve_marker(first));
        let second = v["contents"][3]["parts"][0]["functionResponse"]["response"]["result"]
            .as_str()
            .unwrap();
        assert_eq!(second, "class Foo:\n    x = 1\n");
    }

    #[test]
    fn gemini_sliced_reads_are_different_views() {
        let (_dir, engine) = test_engine();
        let head = "class A:\n    pass\n".repeat(5);
        let tail = "class B:\n    pass\n".repeat(5);
        let mut root = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"name": "Read",
                     "args": {"file_path": "src/foo.py", "offset": 1, "limit": 50}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "Read", "response": {"result": head}}}
                ]},
                {"role": "model", "parts": [
                    {"functionCall": {"name": "Read",
                     "args": {"file_path": "src/foo.py", "offset": 51, "limit": 50}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "Read", "response": {"result": tail}}}
                ]},
            ]
        });
        assert!(
            !collapse_stale_tool_results_gemini(
                &engine,
                &Memo::new(1),
                &mut Summary::default(),
                &mut root
            ),
            "a different slice of the same file is not a superseding read"
        );
        let first = root["contents"][1]["parts"][0]["functionResponse"]["response"]["result"]
            .as_str()
            .unwrap();
        assert_eq!(first, head);
        let second = root["contents"][3]["parts"][0]["functionResponse"]["response"]["result"]
            .as_str()
            .unwrap();
        assert_eq!(second, tail);
    }

    #[test]
    fn gemini_exact_duplicate_collapses_to_last() {
        let (_dir, engine) = test_engine();
        let repeated = "go test ./...\n".to_string() + &"ok\n".repeat(50);
        let body = serde_json::to_vec(&json!({
            "contents": [
                {"role": "model", "parts": [{"functionCall": {"name": "bash", "args": {}}}]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "bash", "response": {"result": repeated}}}
                ]},
                {"role": "model", "parts": [{"functionCall": {"name": "bash", "args": {}}}]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "bash", "response": {"result": repeated}}}
                ]},
            ]
        }))
        .unwrap();
        let out = rewrite_tool_results_gemini(&engine, 800, &body).expect("should fire");
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert!(
            v["contents"][1]["parts"][0]["functionResponse"]["response"]["result"]
                .as_str()
                .unwrap()
                .contains("identical to a later tool result")
        );
        assert_eq!(
            v["contents"][3]["parts"][0]["functionResponse"]["response"]["result"]
                .as_str()
                .unwrap(),
            repeated
        );
    }

    /// OpenAI / Codex wire: a `read_file` (or `Read`) result must reach the
    /// model verbatim, paired via `tool_call_id`, exactly like Anthropic.
    #[test]
    fn openai_never_compresses_runtime_read_file() {
        let (_dir, engine) = test_engine();
        for name in ["read_file", "Read"] {
            let body = serde_json::to_vec(&json!({
                "messages": [
                    {"role": "assistant", "tool_calls": [{
                        "id": "call_r", "type": "function",
                        "function": {"name": name, "arguments": "{\"path\":\"big.log\"}"}
                    }]},
                    {"role": "tool", "tool_call_id": "call_r", "content": fat_log()}
                ]
            }))
            .unwrap();
            assert!(
                rewrite_tool_results_openai(&engine, 800, &body).is_none(),
                "{name} result must pass through untouched"
            );
        }
    }

    /// Gemini wire: `functionResponse.name` names the tool; a read result
    /// must pass through untouched.
    #[test]
    fn gemini_never_compresses_runtime_read_file() {
        let (_dir, engine) = test_engine();
        let body = serde_json::to_vec(&json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"name": "read_file", "args": {"path": "big.log"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "read_file", "response": {"result": fat_log()}}}
                ]}
            ]
        }))
        .unwrap();
        assert!(rewrite_tool_results_gemini(&engine, 800, &body).is_none());
    }
}
