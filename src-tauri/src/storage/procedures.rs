//! Learned procedures (phase 3.5) — a successful run's action trajectory,
//! saved as a named, re-readable flow.
//!
//! The agent explores a site once (login, export, checkout…), then
//! `save_procedure(name)` captures the step trajectory. Future runs
//! `list_procedures()` / `read_procedure(name)` and follow the proven path
//! instead of re-exploring — exploration once, reuse forever.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

const KEY: &str = "procedures";
const CAP: usize = 100;
const STEPS_CAP: usize = 80;
/// M47 storage budgets: `procedures` lives inside shared `settings.json` and is
/// parsed under the global settings lock on every read/write, so one procedure
/// (and its fields/args) must be strictly bounded BEFORE persistence.
const NAME_MAX_CHARS: usize = 100;
const HOST_MAX_CHARS: usize = 255;
const DESC_MAX_CHARS: usize = 500;
const STEP_ARGS_MAX_BYTES: usize = 4096;
const PROC_MAX_BYTES: usize = 64 * 1024;
use super::STORE_WRITE_LOCK;

/// One recorded action: tool name + its arguments (element ids are recorded
/// as-is; the reader is told ids may shift and to re-resolve them).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcedureStep {
    pub action: String,
    pub args: serde_json::Value,
    /// The tool-result summary (one line) — tells the follower what each step
    /// achieved and where it went wrong, without full page snapshots.
    pub result: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Procedure {
    pub id: String,
    pub name: String,
    pub host: String,
    pub description: String,
    pub steps: Vec<ProcedureStep>,
    pub created_at: i64,
}

/// All procedures. An unreadable list reads as empty HERE: this is the
/// agent's read-only `list_procedures` / `read_procedure` surface, which has
/// nowhere to report an error. Everything that writes goes through
/// [`load_checked`] instead, so nothing is ever saved over the unreadable
/// value (see `storage::load_collection`).
pub fn load(app: &AppHandle) -> Vec<Procedure> {
    load_checked(app).unwrap_or_default()
}

fn load_checked(app: &AppHandle) -> Result<Vec<Procedure>, String> {
    super::load_collection(app, KEY, "procedures")
}

fn save(app: &AppHandle, items: &[Procedure]) -> Result<(), String> {
    // A serialization failure must ABORT the save: storing Value::Null (the
    // old `unwrap_or_default`) and flushing it would make every later load
    // parse-fail → default → the next write wipes the whole list.
    let value = serde_json::to_value(items).map_err(|e| e.to_string())?;
    // Callers hold STORE_WRITE_LOCK around the whole read-modify-write cycle;
    // commit through the locked atomic store transaction (never raw store.save).
    crate::storage::update_store_atomically_locked(app, |map| {
        map.insert(KEY.to_string(), value);
        Ok(())
    })
}

/// Whether `stored` is the procedure `next` replaces: same name AND same
/// host. The name compares trimmed — entries saved before this could carry
/// surrounding whitespace, and the agent's `read_procedure` looks names up
/// trimmed. The host is part of the identity: a "login" learned on one site
/// used to overwrite the "login" of every other.
fn replaced_by(stored: &Procedure, next: &Procedure) -> bool {
    stored.name.trim() == next.name.trim()
        && stored.host.trim().eq_ignore_ascii_case(next.host.trim())
}

/// Put `next` at the front of `items`, replacing the same-named procedure of
/// the same host. Names are stored trimmed for the lookups above.
fn upsert_into(items: &mut Vec<Procedure>, mut next: Procedure) -> Result<(), String> {
    next.name = next.name.trim().chars().take(NAME_MAX_CHARS).collect();
    next.host = next.host.trim().chars().take(HOST_MAX_CHARS).collect();
    next.description = next
        .description
        .trim()
        .chars()
        .take(DESC_MAX_CHARS)
        .collect();
    if next.name.is_empty() {
        return Err("procedure name is required".into());
    }
    cap_procedure_size(&mut next, PROC_MAX_BYTES);
    items.retain(|p| !replaced_by(p, &next));
    items.insert(0, next);
    items.truncate(CAP);
    Ok(())
}

/// Upsert a procedure by name within its host (engine-side; called by the
/// save_procedure tool). Refused while the stored list is unreadable.
pub fn upsert(app: &AppHandle, proc_: Procedure) -> Result<(), String> {
    let _guard = STORE_WRITE_LOCK.lock();
    let mut items = load_checked(app)?;
    upsert_into(&mut items, proc_)?;
    save(app, &items)
}

/// All procedures (UI listing). An unreadable list is reported rather than
/// shown as "no procedures".
///
/// Async + spawn_blocking: the store read/write must not run on the main
/// thread (see `add_bookmark`).
#[tauri::command]
pub async fn list_procedures(app: AppHandle) -> Result<Vec<Procedure>, crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || load_checked(&app))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::io)
}

/// Delete a procedure by id. Refused while the stored list is unreadable —
/// deleting one entry used to save the empty result of that failed read over
/// the whole list.
#[tauri::command]
pub async fn delete_procedure(app: AppHandle, id: String) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || delete_procedure_sync(&app, id))
        .await
        .map_err(crate::error::AppError::from)?
}

fn delete_procedure_sync(app: &AppHandle, id: String) -> Result<(), crate::error::AppError> {
    let _guard = STORE_WRITE_LOCK.lock();
    let filtered: Vec<_> = load_checked(app)
        .map_err(crate::error::AppError::io)?
        .into_iter()
        .filter(|p| p.id != id)
        .collect();
    save(app, &filtered).map_err(crate::error::AppError::from)
}

/// Heuristic: is this string shaped like a secret (password / API token)?
/// Deliberately strict so ordinary prose never matches: no whitespace,
/// >= 8 chars, letters AND digits, plus either an uppercase letter or a
/// > symbol. Such values must never be persisted verbatim into a replayable
/// > procedure — the follower would re-read them into the model's context.
///
/// NOTE: this is only the FALLBACK gate for unnamed values (e.g. a `fill`
/// `value` whose action args don't say what the field is). A key that NAMES
/// a secret is masked unconditionally by [`mask_value`] below — shape checks
/// must never decide whether `"password": "summer2024"` gets persisted.
fn looks_like_secret(v: &str) -> bool {
    if v.len() < 8 || v.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    let has_letter = v.chars().any(|c| c.is_ascii_alphabetic());
    let has_digit = v.chars().any(|c| c.is_ascii_digit());
    if !(has_letter && has_digit) {
        return false;
    }
    let has_upper = v.chars().any(|c| c.is_ascii_uppercase());
    let has_symbol = v.chars().any(|c| !c.is_ascii_alphanumeric());
    has_upper || has_symbol
}

/// Keys that name a secret even when the value itself doesn't look like one.
/// Separators (`-`, `_`, spaces) are stripped first so `api-key`, `api_key`
/// and `apiKey` all normalize to `apikey`, and credential header names
/// (`Authorization`, `Cookie`, `Set-Cookie`, `Proxy-Authorization`) are
/// covered too — curl's `headers` map used to persist Bearer tokens and
/// session cookies verbatim.
pub(super) fn key_is_secret(k: &str) -> bool {
    let compact: String = k
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .collect();
    if matches!(compact.as_str(), "auth" | "xauth" | "authheader") {
        return true;
    }
    if compact == "otp" || compact.starts_with("otp") || compact.ends_with("otp") {
        return true;
    }
    [
        "password",
        "passwd",
        "pwd",
        "secret",
        "token",
        "apikey",
        "authorization",
        "cookie",
        "setcookie",
        "验证码",
        "密码",
    ]
    .iter()
    .any(|s| compact.contains(s))
}

/// Selector text that suggests the target is a credential field — a `fill`
/// aimed at such a field is typing a credential whatever the value looks like.
fn selector_suggests_credential(sel: &str) -> bool {
    let s = sel.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "pwd",
        "otp",
        "captcha",
        "验证码",
        "secret",
    ]
    .iter()
    .any(|k| s.contains(k))
}

/// Mask a string value for persistence. `force` bypasses the shape heuristic
/// (credential-field fills are ALWAYS masked — common passwords like
/// "summer2024" fail `looks_like_secret`, and the replayable procedure is
/// later re-read into the model's context, i.e. sent to the provider).
/// Returns None when the value survives as-is.
fn mask_value(v: &serde_json::Value, force: bool) -> Option<serde_json::Value> {
    match v {
        serde_json::Value::String(s) => {
            if force || looks_like_secret(s) {
                Some(serde_json::json!("***"))
            } else {
                None
            }
        }
        // Numeric / boolean PINs on credential fields are secrets too.
        _ if force && !v.is_null() => Some(serde_json::json!("***")),
        _ => None,
    }
}

/// Minimum length (in characters) for a value to be used as a global
/// substring-replacement needle in [`scrub_result`]. Shorter strings — `"u"`,
/// `"ab"`, `"pwd"` — occur inside ordinary words and turn result lines into
/// `"***"` mojibake instead of hiding anything.
const MIN_HIDDEN_CHARS: usize = 4;

/// A string safe to replace globally in step results, or `None` when it is
/// too short, `***` itself, or pure whitespace (never a needle that matches
/// everywhere or only indentation).
fn secret_needle(s: &str) -> Option<String> {
    if s.chars().count() < MIN_HIDDEN_CHARS || s == "***" || !s.chars().any(|c| !c.is_whitespace())
    {
        return None;
    }
    Some(s.to_string())
}

/// Whether a `fill`/`type` argument map points at a credential field. Check
/// BOTH `element_id` and `selector`: `element_id` is frequently an opaque
/// string like `"12"`, and chaining `.or_else(selector)` after it meant a
/// `Some("12")` short-circuited `selector: "input#password"` entirely.
fn fill_targets_credential_field(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    ["element_id", "selector"].iter().any(|key| {
        obj.get(*key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(selector_suggests_credential)
    })
}

/// Result of masking step args: `hidden` holds safe global-replacement
/// needles; `mask_value_echo` requests targeted masking of the `值=…` echo
/// segment in the result line (set ONLY for `fill`/`type` values that were
/// masked, so plain non-secret fills like `"hello"` keep `"值=hello"`).
struct MaskOutcome {
    hidden: Vec<String>,
    mask_value_echo: bool,
    /// Character length of the masked string `value` (when it was a string),
    /// so the `值=…` echo can be masked by exact length even if the secret
    /// itself contains a delimiter such as `，` or `)`.
    mask_value_echo_chars: Option<usize>,
}

/// Append a secret value as a global needle, plus a 57-char prefix needle for
/// secrets longer than 57 chars (a prefix cut mid-token by `valueNow` or the
/// line limit must never leave a recognizable plaintext head behind). Never
/// adds strings shorter than `MIN_HIDDEN_CHARS`.
fn push_secret_needles(s: &str, hidden: &mut Vec<String>) {
    if let Some(full) = secret_needle(s) {
        if s.chars().count() > 57 {
            let prefix: String = s.chars().take(57).collect();
            hidden.push(prefix);
        }
        hidden.push(full);
    }
}

/// Mask secret-bearing argument maps in place, RECURSIVELY:
/// - `fill`/`type` values are masked when the action targets a credential
///   field (element id/selector names one) or the value looks like a secret;
/// - any key that names a secret is masked WHOLE, regardless of its value's
///   shape or type;
/// - `url`/`href` values lose query params that name secrets (magic-login
///   links like `.../reset?token=abc123` persisted verbatim leak the token).
fn mask_args(action: &str, args: &mut serde_json::Value) -> MaskOutcome {
    let mut out = MaskOutcome {
        hidden: Vec::new(),
        mask_value_echo: false,
        mask_value_echo_chars: None,
    };
    if !args.is_object() {
        // Non-object summary payloads on fill/type could be raw JSON carrying
        // the typed secret — never persist them verbatim.
        if matches!(action, "fill" | "type") && args.is_string() {
            *args = serde_json::json!("***");
        }
        return out;
    }
    if let Some(obj) = args.as_object_mut() {
        if let Some(summary) = obj.get("summary").and_then(|v| v.as_str()) {
            // Defense in depth for legacy summarized args (`{"summary": ...}`):
            // newer summarizers keep `value` and object keys instead. Never
            // persist raw summary JSON for fill/type.
            let replacement = if matches!(action, "fill" | "type") {
                serde_json::json!("***")
            } else {
                serde_json::Value::String(scrub_url_secrets(summary))
            };
            obj.insert("summary".into(), replacement);
        }
        if matches!(action, "fill" | "type") {
            let credential_field = fill_targets_credential_field(obj);
            if let Some(masked) = obj
                .get("value")
                .and_then(|v| mask_value(v, credential_field))
            {
                if let Some(orig) = obj.get("value").and_then(|v| v.as_str()) {
                    push_secret_needles(orig, &mut out.hidden);
                    out.mask_value_echo_chars = Some(orig.chars().count());
                }
                out.mask_value_echo = true;
                obj.insert("value".into(), masked);
            }
        }
    }
    // Defensive RECURSIVE sweep (nested objects included) for any secret-named
    // key a tool introduces, plus URL query-param scrubbing.
    mask_secret_keys(args, &mut out.hidden);
    out
}

/// Walk a JSON value: keys that name a secret are replaced WHOLE with ***
/// and their string values (when [`secret_needle`] deems them safe) appended
/// to `hidden`; `url`/`href` strings have secret-named query params scrubbed.
/// When a secret-named key holds an object/array (e.g. a nested `auth` map),
/// its leaves are masked for storage without feeding non-secret labels into
/// `hidden` — `{"auth":{"type":"basic","user":"u"}}` must never turn every
/// `"u"` or `"basic"` in the step result into `"***"`.
fn mask_secret_keys(v: &mut serde_json::Value, hidden: &mut Vec<String>) {
    mask_secret_keys_inner(v, hidden, false);
}

fn mask_secret_keys_inner(v: &mut serde_json::Value, hidden: &mut Vec<String>, in_sensitive: bool) {
    match v {
        serde_json::Value::Object(obj) => {
            for (k, val) in obj.iter_mut() {
                let key_secret = key_is_secret(k);
                let sensitive = in_sensitive || key_secret;
                if sensitive && !val.is_object() && !val.is_array() {
                    if let Some(s) = val.as_str() {
                        // A secret-named key's string value IS a secret
                        // (subject to min length for global replacement).
                        // A non-secret-named leaf inside a sensitive container
                        // (e.g. `auth.type`, `auth.user`) is masked in args but
                        // only scrubbed from result text when it looks like a
                        // real token — never labels like "basic" or `"u"`.
                        if key_secret || (in_sensitive && looks_like_secret(s)) {
                            push_secret_needles(s, hidden);
                        }
                    }
                    *val = serde_json::json!("***");
                } else if !sensitive && (k == "url" || k == "href") {
                    if let Some(s) = val.as_str().map(|s| s.to_string()) {
                        *val = serde_json::Value::String(scrub_url_secrets(&s));
                    }
                } else {
                    mask_secret_keys_inner(val, hidden, sensitive);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for it in items.iter_mut() {
                // A scalar under a secret-named key (`{"tokens": ["sk-…"]}`) is
                // a secret too: recursing into it only reached the no-op
                // scalar arm and left it in clear text, where the whole value
                // used to be replaced.
                if in_sensitive && !it.is_object() && !it.is_array() {
                    if let Some(s) = it.as_str() {
                        push_secret_needles(s, hidden);
                    }
                    *it = serde_json::json!("***");
                } else {
                    mask_secret_keys_inner(it, hidden, in_sensitive);
                }
            }
        }
        _ => {}
    }
}

/// Strip `user:pass@` userinfo from a URL so credentials embedded in a URL
/// (Basic auth, proxy URLs) never reach persisted procedures, prompts or
/// audit logs. Only the authority's `@` is rewritten; the rest of the URL
/// keeps its exact original layout.
pub(super) fn scrub_userinfo(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let rest_start = scheme_end + 3;
    let rest = &url[rest_start..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if let Some(at) = authority.rfind('@') {
        let mut out = String::with_capacity(url.len());
        out.push_str(&url[..rest_start]);
        out.push_str("***@");
        out.push_str(&rest[at + 1..]);
        return out;
    }
    url.to_string()
}

/// Exact query parameter names (ASCII case-insensitive, percent-decoded)
/// whose values must never be persisted in URLs. Extends the historical list
/// with OAuth `code` and common secret spellings (`client_secret` etc.).
/// Structured args still use `key_is_secret` for substring matching.
const URL_SECRET_QUERY_NAMES: &[&str] = &[
    "token",
    "password",
    "passwd",
    "secret",
    "apikey",
    "api_key",
    "api-key",
    "api_secret",
    "api-secret",
    "client_secret",
    "client-secret",
    "access_token",
    "access-token",
    "refresh_token",
    "refresh-token",
    "id_token",
    "id-token",
    "code",
    "auth",
    "authorization",
    "key",
    "signature",
    "sig",
    "session",
    "sessionid",
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
];

fn query_name_is_secret(decoded_name: &str) -> bool {
    let lower = decoded_name.to_ascii_lowercase();
    URL_SECRET_QUERY_NAMES.contains(&lower.as_str())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// If `bytes[idx]` starts a `%HH` triplet, return `(decoded_byte, 3)`.
fn pct_triplet_at(bytes: &[u8], idx: usize) -> Option<(u8, usize)> {
    if bytes.get(idx).copied() != Some(b'%') || idx + 2 >= bytes.len() {
        return None;
    }
    let hi = hex_nibble(bytes[idx + 1])?;
    let lo = hex_nibble(bytes[idx + 2])?;
    Some((hi * 16 + lo, 3))
}

/// Same decoding rule as `Url::query_pairs()` / form-urlencoded keys:
/// `%HH` percent-decoded and `+` decoded to space. Non-UTF8 bytes are replaced
/// lossily (they cannot match an ASCII secret name afterwards).
fn decode_query_param_name(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            decoded.push(b' ');
            i += 1;
        } else if let Some((b, n)) = pct_triplet_at(bytes, i) {
            decoded.push(b);
            i += n;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn is_param_start_delim(decoded_byte: u8) -> bool {
    matches!(decoded_byte, b'?' | b'&' | b';')
}

fn is_literal_boundary_byte(b: u8) -> bool {
    matches!(b, b'?' | b'&' | b'#' | b';')
}

/// Find the next parameter-start boundary at or after `from`: literal `? & # ;`
/// or percent-encoded `%3F` (`?`), `%26` (`&`), `%3B` (`;`) so encoded `&`/`?`
/// separators cannot hide a following secret key. Byte scanning never matches
/// inside UTF-8 continuation bytes (all matched bytes are ASCII).
fn find_next_param_boundary(out: &str, from: usize) -> Option<usize> {
    let bytes = out.as_bytes();
    let mut i = from.min(bytes.len());
    while i < bytes.len() {
        let b = bytes[i];
        if is_literal_boundary_byte(b) {
            return Some(i);
        }
        if b == b'%' {
            if let Some((dec, 3)) = pct_triplet_at(bytes, i) {
                if is_param_start_delim(dec) {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Scrub ONE candidate parameter starting at `name_start` (byte just after a
/// parameter-start delimiter, or 0 for a bare `token=...` string at offset 0).
/// Returns the next search cursor (always a valid UTF-8 char boundary).
/// Value spans stop at LITERAL `&` / `#` only — `%26` inside a secret value
/// belongs to that value and is masked along with it, never left as `%26<tail>`.
fn scrub_param_candidate_at(out: &mut String, name_start: usize) -> usize {
    let bytes = out.as_bytes();
    let len = bytes.len();
    let mut j = name_start.min(len);
    let mut sep: Option<(usize, usize)> = None;

    while j < len {
        let b = bytes[j];
        if b == b'=' {
            sep = Some((j, 1));
            break;
        }
        if b == b'%' {
            if let Some((dec, n)) = pct_triplet_at(bytes, j) {
                // Encoded `=` also separates key and value (`token%3DSECRET`);
                // encoded `&` / `;` / `?` before any `=` is the next boundary.
                if dec == b'=' {
                    sep = Some((j, n));
                    break;
                }
                if is_param_start_delim(dec) {
                    break;
                }
            }
        }
        // Literal next boundary reached without `=` → candidate has no value.
        if is_literal_boundary_byte(b) {
            break;
        }
        // Prose / markup terminators before `=` (never start matching across a
        // whole sentence looking for an unrelated `=`).
        if b.is_ascii_whitespace()
            || b.is_ascii_control()
            || matches!(b, b'"' | b'\'' | b'`' | b'<' | b'>')
        {
            break;
        }
        j += 1;
    }

    let Some((sep_pos, sep_len)) = sep else {
        // `j` sits at an ASCII terminator byte or `len` → char boundary.
        return j.max(name_start);
    };

    let raw_name = &out[name_start.min(sep_pos)..sep_pos];
    let decoded_name = decode_query_param_name(raw_name);
    let value_start = sep_pos + sep_len;
    if query_name_is_secret(&decoded_name) {
        // Literal whitespace/quotes/brackets are NOT part of a URL query value
        // (spaces in URLs are percent-encoded), and may start trailing prose
        // such as `token=abc 后缀保留` or a whole note sentence. Stop there so
        // masking never eats the explanatory text after a secret value.
        let value_end = out[value_start..]
            .find(|c: char| {
                matches!(c, '&' | '#' | ';' | '"' | '\'' | '`' | '<' | '>' | ')' | ']' | '}')
                    || c.is_whitespace()
                    || c.is_control()
            })
            .map(|rel| value_start + rel)
            .unwrap_or(out.len());
        out.replace_range(value_start..value_end, "***");
        value_start + 3
    } else {
        // Ordinary parameter: skip to the end of its value without touching a
        // single byte of it — `%26` inside a value belongs to that value under
        // `query_pairs()` semantics too. Literal `;` / `?` still stop the skip:
        // older consumers wrote `;`-separated params and redirect URLs nest a
        // `?token=...` inside an ordinary `next=` value; those must remain
        // visible to the boundary scan so the nested secret is still masked.
        out[value_start..]
            .find(['&', '#', '?', ';'])
            .map(|rel| value_start + rel)
            .unwrap_or(out.len())
    }
}

/// Whether byte 0 of a non-delimiter-prefixed string is a bare credential
/// parameter whose name is specific enough not to be ordinary prose (`code=`).
fn bare_offset_zero_name_is_unambiguous(out: &str) -> bool {
    let bytes = out.as_bytes();
    let mut j = 0usize;
    while j < bytes.len() {
        if bytes[j] == b'=' {
            let name = decode_query_param_name(&out[..j]).to_ascii_lowercase();
            return matches!(
                name.as_str(),
                "token"
                    | "password"
                    | "passwd"
                    | "secret"
                    | "apikey"
                    | "api_key"
                    | "api-key"
                    | "authorization"
                    | "client_secret"
                    | "access_token"
                    | "refresh_token"
                    | "id_token"
            );
        }
        if is_literal_boundary_byte(bytes[j])
            || bytes[j].is_ascii_whitespace()
            || bytes[j].is_ascii_control()
            || pct_triplet_at(bytes, j).is_some_and(|(dec, _)| is_param_start_delim(dec))
        {
            return false;
        }
        j += 1;
    }
    false
}

/// Replace the value of secret-named query parameters in a URL (or bare URL
/// string inside page/result text) with ***. Runs `scrub_userinfo` first and
/// preserves original layout AND non-sensitive pairs byte-for-byte (unlike
/// `query_pairs_mut()` which re-serializes `%20`→`+` etc.). Handles
/// percent-encoded parameter names (`%74oken`), encoded `=` / `&` separators,
/// mixed case, fragments (`#token=...`), and works on non-parseable strings
/// (prose, partial URLs, trailing text) without requiring `Url::parse` to
/// succeed. Used directly by site_knowledge as well.
pub(super) fn scrub_url_secrets(url: &str) -> String {
    let mut out = scrub_userinfo(url);
    if out.is_empty() {
        return out;
    }

    // Bare `token=...` at byte 0 (historical fallback treated offset 0 as
    // preceded by `?`). Only high-specificity credential names qualify for the
    // no-delimiter offset-0 form: short common words like `code`, `key` or `auth`
    // also start ordinary notes ("code=四位数字验证码", "key=提交按钮"). URLs in
    // prose always carry `?code=...` / `#code=...` and are still caught below.
    let mut cursor = 0usize;
    let starts_with_delim = {
        let bytes = out.as_bytes();
        bytes.first().is_some_and(|b| is_literal_boundary_byte(*b))
            || pct_triplet_at(bytes, 0).is_some_and(|(dec, _)| is_param_start_delim(dec))
    };
    if !starts_with_delim && bare_offset_zero_name_is_unambiguous(&out) {
        cursor = scrub_param_candidate_at(&mut out, 0);
    }

    while let Some(boundary) = find_next_param_boundary(&out, cursor) {
        let delim_len = if out.as_bytes()[boundary] == b'%' {
            3
        } else {
            1
        };
        let name_start = boundary + delim_len;
        let next_cursor = scrub_param_candidate_at(&mut out, name_start);
        // Strict progress: next_cursor >= name_start > boundary, and max also
        // covers the empty-name case (`?&token=x`).
        cursor = next_cursor.max(name_start);
    }
    out
}

/// The first line of a step's result, with everything the args masking hid
/// taken out of it too. The result mirrors the args: the fill/type summary
/// reports the field's new value (`值=…`) and a navigation echoes its URL, so
/// masking the args alone just moved the secret into the result — which is
/// replayed into the model's context exactly like the args are. Scrubbed
/// BEFORE the line is cut, so a value longer than the cut cannot survive as
/// a visible prefix.
/// Replace a NON-EMPTY `值=<segment>` echo in `line` with `值=***` without
/// touching text outside the segment (and without global needle replacement,
/// which would mangle short PINs like `"12"`). Delimiters are the structural
/// separators emitted by the fill/type result formatter. Empty segment left
/// as-is (`"ok（值="` / `"ok（值=）"` leaks nothing).
fn mask_value_echo_segment(line: &str, value_chars: Option<usize>) -> String {
    const MARK: &str = "值=";
    let Some(pos) = line.find(MARK) else {
        return line.to_string();
    };
    let start = pos + MARK.len();
    let rest = &line[start..];
    let seg_len = match value_chars {
        // Known string length: mask exactly that many chars so delimiters
        // inside the secret (`Pass)word`, `a，b`) cannot cut the mask short
        // and leave a suffix behind. If the line is shorter, mask the rest.
        Some(n) if n > 0 => rest
            .char_indices()
            .nth(n)
            .map(|(i, _)| i)
            .unwrap_or(rest.len()),
        _ => rest
            .find(['，', '）', ')', '\n', '\r'])
            .unwrap_or(rest.len()),
    };
    if seg_len == 0 {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    out.push_str(&line[..start]);
    out.push_str("***");
    out.push_str(&rest[seg_len..]);
    out
}

fn scrub_result(
    result: &str,
    hidden: &[String],
    mask_value_echo: bool,
    mask_value_echo_chars: Option<usize>,
) -> String {
    let mut line = result.lines().next().unwrap_or("").to_string();
    if mask_value_echo {
        line = mask_value_echo_segment(&line, mask_value_echo_chars);
    }
    for secret in hidden {
        line = line.replace(secret.as_str(), "***");
    }
    scrub_url_secrets(&line)
        .chars()
        .take(RESULT_MAX_CHARS)
        .collect()
}

fn json_size_bytes(v: &serde_json::Value) -> usize {
    serde_json::to_vec(v).map(|b| b.len()).unwrap_or(usize::MAX)
}

/// Recursively shorten string leaves and cap object key count / array item
/// count. Used ONLY AFTER secret masking, so it never unmasks anything.
fn shrink_json_value(
    v: &serde_json::Value,
    str_chars: usize,
    max_keys: usize,
    max_items: usize,
) -> serde_json::Value {
    match v {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            // Keep semantic keys first so `value` (often already `"***"`) or
            // `selector` survive key-dropping ahead of incidental metadata.
            const PRIORITY: [&str; 4] = ["value", "selector", "element_id", "url"];
            for pk in PRIORITY {
                if out.len() >= max_keys {
                    break;
                }
                if let Some(val) = map.get(pk) {
                    out.insert(
                        pk.to_string(),
                        shrink_json_value(val, str_chars, max_keys, max_items),
                    );
                }
            }
            for (k, val) in map {
                if out.len() >= max_keys {
                    break;
                }
                if !PRIORITY.contains(&k.as_str()) {
                    out.insert(
                        k.clone(),
                        shrink_json_value(val, str_chars, max_keys, max_items),
                    );
                }
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .take(max_items)
                .map(|it| shrink_json_value(it, str_chars, max_keys, max_items))
                .collect(),
        ),
        serde_json::Value::String(s) => {
            serde_json::Value::String(s.chars().take(str_chars).collect())
        }
        other => other.clone(),
    }
}

/// Bound `args` JSON to `max_bytes` AFTER masking has already run. First tries
/// progressively shorter string leaves (200 → 80 → 32 → 16 chars) and fewer
/// keys/items per container (24 keys cap on first pass), never resurrecting
/// unmasked strings. Always returns valid JSON within budget (for sane
/// budgets >= 64 bytes).
fn cap_args_json_size(v: &serde_json::Value, max_bytes: usize) -> serde_json::Value {
    if json_size_bytes(v) <= max_bytes {
        return v.clone();
    }
    for (str_chars, max_keys, max_items) in [(200, 24, 32), (80, 24, 16), (32, 16, 8), (16, 8, 4)] {
        let candidate = shrink_json_value(v, str_chars, max_keys, max_items);
        if json_size_bytes(&candidate) <= max_bytes {
            return candidate;
        }
    }
    // Tiny fallback for pathological budgets: keep only a short `value` key if
    // it fits, otherwise an empty JSON object.
    if let Some(val) = v.get("value") {
        let minimal = serde_json::json!({
            "value": shrink_json_value(val, 16, 1, 1)
        });
        if json_size_bytes(&minimal) <= max_bytes {
            return minimal;
        }
    }
    if max_bytes >= 2 {
        serde_json::json!({})
    } else {
        serde_json::Value::Null
    }
}

/// Enforce whole-procedure serialized budget (`max_bytes`) by progressively
/// shrinking step args and, as a last resort, dropping trailing steps.
fn cap_procedure_size(p: &mut Procedure, max_bytes: usize) {
    p.name = p.name.chars().take(NAME_MAX_CHARS).collect();
    p.host = p.host.chars().take(HOST_MAX_CHARS).collect();
    p.description = p.description.chars().take(DESC_MAX_CHARS).collect();
    p.steps.truncate(STEPS_CAP);
    for s in &mut p.steps {
        s.action = s.action.trim().chars().take(80).collect();
        s.result = s.result.chars().take(RESULT_MAX_CHARS).collect();
        s.args = cap_args_json_size(&s.args, STEP_ARGS_MAX_BYTES);
    }
    if procedure_serialized_len(p) <= max_bytes {
        return;
    }
    for arg_budget in [2048, 1024, 512, 128] {
        for s in &mut p.steps {
            s.args = cap_args_json_size(&s.args, arg_budget);
        }
        if procedure_serialized_len(p) <= max_bytes {
            return;
        }
    }
    // Binary search the largest prefix of steps that fits the budget.
    let (mut lo, mut hi, mut best) = (0usize, p.steps.len(), 0usize);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let mut cand = p.clone();
        cand.steps.truncate(mid);
        if procedure_serialized_len(&cand) <= max_bytes {
            best = mid;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    p.steps.truncate(best);
}

fn procedure_serialized_len(p: &Procedure) -> usize {
    serde_json::to_vec(p).map(|b| b.len()).unwrap_or(usize::MAX)
}

/// Longest kept step result, in characters.
const RESULT_MAX_CHARS: usize = 120;

/// Compact the run's step records into procedure steps: only real actions with
/// their args; wait/get_state style observation steps are kept (they encode
/// the flow's synchronization points), `done` is dropped.
pub fn from_run_steps(steps: &[serde_json::Value]) -> Vec<ProcedureStep> {
    let mut out = Vec::new();
    for s in steps {
        let Some(action) = s.get("action").and_then(|a| a.as_str()) else {
            continue;
        };
        if action == "done" {
            continue;
        }
        let mut args = s.get("args").cloned().unwrap_or(serde_json::Value::Null);
        let outcome = mask_args(action, &mut args);
        // Cap args AFTER masking so size capping can never reorder raw secrets
        // back into the persisted payload.
        args = cap_args_json_size(&args, STEP_ARGS_MAX_BYTES);
        // One line so a replayed procedure stays prompt-sized.
        let result = s
            .get("result")
            .and_then(|r| r.as_str())
            .map(|r| {
                scrub_result(
                    r,
                    &outcome.hidden,
                    outcome.mask_value_echo,
                    outcome.mask_value_echo_chars,
                )
            })
            .unwrap_or_default();
        out.push(ProcedureStep {
            action: action.to_string(),
            args,
            result,
        });
        if out.len() >= STEPS_CAP {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secret_named_keys_mask_unconditionally() {
        // "letmein2024" fails the shape heuristic (no upper, no symbol) — the
        // key alone must still force masking.
        let mut args = json!({"password": "letmein2024", "note": "ordinary text"});
        mask_args("navigate", &mut args);
        assert_eq!(args["password"], json!("***"));
        assert_eq!(args["note"], json!("ordinary text"));
    }

    #[test]
    fn credential_field_fill_masks_any_value() {
        let mut args = json!({"element_id": "12", "value": "summer2024"});
        mask_args("fill", &mut args);
        assert_eq!(
            args["value"],
            json!("summer2024"),
            "plain field, plain value: kept"
        );

        let mut args = json!({"element_id": "input#login-password", "value": "summer2024"});
        mask_args("fill", &mut args);
        assert_eq!(
            args["value"],
            json!("***"),
            "password-ish field: masked regardless of shape"
        );
    }

    #[test]
    fn fill_value_shaped_like_secret_masks_on_plain_fields() {
        let mut args = json!({"element_id": "5", "value": "sk-Live9x2Qz"});
        mask_args("fill", &mut args);
        assert_eq!(args["value"], json!("***"));
    }

    #[test]
    fn nested_secret_keys_mask_recursively() {
        let mut args = json!({"payload": {"auth": {"token": "abcdefgh123"}, "name": "ok"}});
        mask_args("evaluate", &mut args);
        assert_eq!(args["payload"]["auth"]["token"], json!("***"));
        assert_eq!(args["payload"]["name"], json!("ok"));
    }

    #[test]
    fn url_query_secret_params_scrubbed() {
        let mut args = json!({"url": "https://x.test/reset?token=abc123XY&next=/home#frag"});
        mask_args("navigate", &mut args);
        assert_eq!(
            args["url"],
            json!("https://x.test/reset?token=***&next=/home#frag")
        );
    }

    #[test]
    fn credential_header_names_and_separators_are_masked() {
        let mut args = json!({
            "headers": {
                "Authorization": "Bearer sk-abc123",
                "Cookie": "sid=deadbeef",
                "Set-Cookie": "sid=deadbeef",
                "api-key": "key123",
                "X-Api-Key": "key456",
                "OTP": "123456",
            },
            "normal": "hello"
        });
        mask_args("curl", &mut args);
        for k in [
            "Authorization",
            "Cookie",
            "Set-Cookie",
            "api-key",
            "X-Api-Key",
            "OTP",
        ] {
            assert_eq!(args["headers"][k], json!("***"), "{k} must be masked");
        }
        assert_eq!(args["normal"], json!("hello"));
        // Keys that merely start with "auth" as a word (author) stay intact.
        assert!(!key_is_secret("author"));
        assert!(!key_is_secret("authority"));
    }

    /// The recursive sweep replaced a secret-named ARRAY wholesale before it
    /// learned to descend into objects — a list of tokens must not come back
    /// in clear text, and the masked values must still reach `hidden`.
    #[test]
    fn scalar_arrays_under_secret_keys_are_masked() {
        let mut args = json!({
            "tokens": ["sk-live-1", 42],
            "cookie": ["sid=deadbeef"],
            "auth": { "Authorization": ["Bearer abc"] },
            "tags": ["sk-live-1"],
        });
        let hidden = mask_args("curl", &mut args).hidden;
        assert_eq!(args["tokens"], json!(["***", "***"]));
        assert_eq!(args["cookie"], json!(["***"]));
        assert_eq!(args["auth"]["Authorization"], json!(["***"]));
        // Not under a secret-named key: untouched.
        assert_eq!(args["tags"], json!(["sk-live-1"]));
        assert!(hidden.contains(&"sk-live-1".to_string()));
        assert!(hidden.contains(&"sid=deadbeef".to_string()));
        assert!(hidden.contains(&"Bearer abc".to_string()));
    }

    #[test]
    fn numeric_element_id_does_not_short_circuit_selector_for_fill_masking() {
        let mut args =
            json!({"element_id": 7, "selector": "input#password", "value": "summer2024"});
        mask_args("fill", &mut args);
        assert_eq!(args["value"], json!("***"));
    }

    #[test]
    fn string_element_id_does_not_short_circuit_selector_for_fill_masking() {
        // Opaque string id `"12"` is Some, so `element_id.or_else(selector)`
        // used to skip `selector` and leak a credential fill's value.
        let mut args =
            json!({"element_id": "12", "selector": "input#password", "value": "summer2024"});
        let hidden = mask_args("fill", &mut args).hidden;
        assert_eq!(args["value"], json!("***"));
        assert!(hidden.contains(&"summer2024".to_string()));

        // Either side naming a credential field is enough; neither naming one
        // leaves an ordinary value alone.
        let mut by_id =
            json!({"element_id": "#login-passwd", "selector": "#search", "value": "summer2024"});
        mask_args("fill", &mut by_id);
        assert_eq!(by_id["value"], json!("***"));
        let mut plain = json!({"element_id": "12", "selector": "#search", "value": "summer2024"});
        mask_args("fill", &mut plain);
        assert_eq!(plain["value"], json!("summer2024"));
    }

    #[test]
    fn auth_container_labels_never_mangle_ordinary_result_words() {
        let mut args = json!({"auth": {"type": "basic", "user": "u", "password": "letmein2024"}});
        let hidden = mask_args("curl", &mut args).hidden;
        assert_eq!(args["auth"]["type"], json!("***"));
        assert_eq!(args["auth"]["user"], json!("***"));
        assert_eq!(args["auth"]["password"], json!("***"));
        assert!(
            !hidden.iter().any(|h| h == "basic" || h == "u"),
            "{hidden:?}"
        );
        assert!(hidden.contains(&"letmein2024".to_string()));

        let out = from_run_steps(&[json!({
            "action": "curl",
            "args": {"auth": {"type": "basic", "user": "u", "password": "letmein2024"}},
            "result": "user u authenticated with basic auth using letmein2024; usage ok"
        })]);
        assert_eq!(
            out[0].result,
            "user u authenticated with basic auth using ***; usage ok"
        );
        assert!(out[0].result.contains("basic") && out[0].result.contains("user u"));
    }

    #[test]
    fn short_secret_key_values_mask_in_args_without_global_scrub_mojibake() {
        // A 1-char password is masked in the persisted args, but replacing
        // `"u"` globally in the result line would wreck every word with a u.
        let out = from_run_steps(&[json!({
            "action": "evaluate",
            "args": {"password": "u", "token": "   ", "user": "u"},
            "result": "output failed for user u: must return a value"
        })]);
        assert_eq!(out[0].args["password"], json!("***"));
        assert_eq!(
            out[0].result,
            "output failed for user u: must return a value"
        );

        // Non-secret-named leaves inside a sensitive container still reach
        // `hidden` when the value itself has real token shape.
        let out = from_run_steps(&[json!({
            "action": "curl",
            "args": {"auth": {"scheme": "bearer", "credential": "Abcd1234Efgh"}},
            "result": "sent credential Abcd1234Efgh"
        })]);
        assert_eq!(out[0].args["auth"]["credential"], json!("***"));
        assert_eq!(out[0].result, "sent credential ***");
    }

    #[test]
    fn url_userinfo_and_extra_secret_params_are_scrubbed() {
        let mut args =
            json!({"url": "https://alice:hunter2@x.test/path?api-key=abc&signature=xyz&page=2"});
        mask_args("navigate", &mut args);
        assert_eq!(
            args["url"],
            json!("https://***@x.test/path?api-key=***&signature=***&page=2")
        );
        assert_eq!(
            scrub_url_secrets("https://user:pass@x.test/a"),
            "https://***@x.test/a"
        );
    }

    #[test]
    fn url_without_secrets_untouched() {
        let mut args = json!({"url": "https://x.test/list?page=2&sort=top"});
        mask_args("navigate", &mut args);
        assert_eq!(args["url"], json!("https://x.test/list?page=2&sort=top"));
    }

    #[test]
    fn short_secret_at_url_end_does_not_panic() {
        // Regression: a replacement at the very end used to advance the search
        // offset past the STALE lowercase snapshot's length and panic on the
        // next slice (byte index out of bounds).
        let mut args = json!({"url": "https://x.test/?auth=1"});
        mask_args("navigate", &mut args);
        assert_eq!(args["url"], json!("https://x.test/?auth=***"));
    }

    #[test]
    fn second_secret_in_same_url_is_fully_scrubbed() {
        // Regression: after the first replacement the stale index snapshot
        // spliced `***` at a wrong offset, leaving the second secret's head
        // visible ("SECR***").
        let mut args = json!({"url": "https://x.test/?token=SECRET1&token=SECRET2"});
        mask_args("navigate", &mut args);
        assert_eq!(args["url"], json!("https://x.test/?token=***&token=***"));
    }

    #[test]
    fn url_percent_encoded_names_case_fragment_and_encoded_separators_are_scrubbed() {
        // Percent-encoded parameter name (`%74oken` = `token`).
        assert_eq!(
            scrub_url_secrets("https://x.test/cb?%74oken=SECRET"),
            "https://x.test/cb?%74oken=***"
        );
        // Mixed case in both literal and percent-encoded hex/name chars.
        assert_eq!(
            scrub_url_secrets("https://x.test/cb?ToKeN=ONE&%41Pi_K%45y=TWO"),
            "https://x.test/cb?ToKeN=***&%41Pi_K%45y=***"
        );
        // Fragment secrets (SPA access_token / OAuth hash token).
        assert_eq!(
            scrub_url_secrets("https://x.test/#token=SECRET&state=keep"),
            "https://x.test/#token=***&state=keep"
        );
        // OAuth `code` added to sensitive set.
        assert_eq!(
            scrub_url_secrets("https://x.test/cb?code=AUTHCODE&state=xyz"),
            "https://x.test/cb?code=***&state=xyz"
        );
        // Value containing percent-encoded `&`: entire value masked, no tail leak.
        assert_eq!(
            scrub_url_secrets("https://x.test/?token=abc%26def&page=2&token=two"),
            "https://x.test/?token=***&page=2&token=***"
        );
        // Percent-encoded `=` separator and encoded `&` param separator
        // (`%26token=...` before any literal `=` acts as a param boundary).
        assert_eq!(
            scrub_url_secrets("https://x.test/?token%3DSECRET&next=1"),
            "https://x.test/?token%3D***&next=1"
        );
        assert_eq!(
            scrub_url_secrets("https://x.test/?flag%26token=HIDDEN"),
            "https://x.test/?flag%26token=***"
        );
        assert_eq!(
            scrub_url_secrets("https://x.test/?%26token=HIDDEN2"),
            "https://x.test/?%26token=***"
        );
        // Userinfo scrubbed FIRST and not lost when query is percent-encoded.
        assert_eq!(
            scrub_url_secrets("https://alice:hunter2@x.test/?%74oken=SECRET#code=XYZ"),
            "https://***@x.test/?%74oken=***#code=***"
        );
        // Semicolon-separated params and a nested redirect URL query must not
        // let the preceding ordinary value hide a following secret.
        assert_eq!(
            scrub_url_secrets("https://x.test/p?a=1;token=SECRET"),
            "https://x.test/p?a=1;token=***"
        );
        assert_eq!(
            scrub_url_secrets("https://sso.test/login?next=https://app/cb?token=SECRET"),
            "https://sso.test/login?next=https://app/cb?token=***"
        );
    }

    #[test]
    fn url_encoded_secrets_scrubbed_in_non_url_prose_and_ordinary_params_untouched() {
        // url::Url::parse fails on surrounding prose / non-URL bare text — the
        // layout-preserving fallback must still scrub encoded names.
        let prose = "跳转链接 https://x.test/login?%74oken=SECRET&next=/home 后缀保留 #token=FRAG";
        let scrubbed = scrub_url_secrets(prose);
        assert!(
            scrubbed.contains("?%74oken=***&next=/home 后缀保留"),
            "{scrubbed}"
        );
        assert!(scrubbed.ends_with("#token=***"), "{scrubbed}");
        assert!(!scrubbed.contains("SECRET"), "{scrubbed}");
        assert!(!scrubbed.contains("FRAG"), "{scrubbed}");

        // Ordinary parameters (including their exact original encoding and
        // values that merely contain `%26` or empty values) stay byte-identical.
        let clean = "https://x.test/list?page=2&sort=top&q=a%20b%26c&empty=&next=%74oken%3DKEEP&redirect=https%3A%2F%2Fy.test%2F%3Fx%3D1";
        assert_eq!(scrub_url_secrets(clean), clean);
        assert_eq!(scrub_url_secrets("token=SECRET&ok=1"), "token=***&ok=1");
        assert_eq!(
            scrub_url_secrets("token=abc 后续说明保留"),
            "token=*** 后续说明保留"
        );
        assert_eq!(
            scrub_url_secrets("跳转 https://x.test/cb?token=abc 后缀保留"),
            "跳转 https://x.test/cb?token=*** 后缀保留"
        );
        // Ordinary notes / tool summaries must not be mangled as bare query params.
        assert_eq!(
            scrub_url_secrets("code=四位数字验证码"),
            "code=四位数字验证码"
        );
        assert_eq!(scrub_url_secrets("key=提交按钮"), "key=提交按钮");
        assert_eq!(scrub_url_secrets("code=200 rows=50"), "code=200 rows=50");
        // Explicit query/fragment delimiters still scrub `code` / `key`.
        assert_eq!(
            scrub_url_secrets("https://x.test/cb?code=AUTH&key=SECRET"),
            "https://x.test/cb?code=***&key=***"
        );

        // Verify via url::Url::parse + query_pairs() too: parsed decoded token
        // value really IS "***", not a half-masked secret.
        let parsed = url::Url::parse(&scrub_url_secrets("https://x.test/?%74oken=SECRET")).unwrap();
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(pairs, vec![("token".to_string(), "***".to_string())]);
    }

    // --- the result line mirrors what the args masking hid ------------------

    #[test]
    fn a_masked_fill_value_is_masked_in_the_result_too() {
        // The action summary reports the field's new value; masking the args
        // alone left the password in the result, which is replayed into the
        // model's context just the same.
        let out = from_run_steps(&[json!({
            "action": "fill",
            "args": {"element_id": "input#login-password", "value": "summer2024"},
            "result": "ok（DOM 变化，值=summer2024，真实点击）\nfresh ids: 12, 13"
        })]);
        assert_eq!(out[0].args["value"], json!("***"));
        assert_eq!(out[0].result, "ok（DOM 变化，值=***，真实点击）");
    }

    #[test]
    fn a_masked_value_is_scrubbed_before_the_result_is_cut() {
        // A value longer than the kept line: cut first, its visible prefix
        // would have stayed in the result.
        let long = "S3cret".repeat(30);
        let out = from_run_steps(&[json!({
            "action": "type",
            "args": {"selector": "#otp", "value": long},
            "result": format!("ok（值={long}）")
        })]);
        assert!(!out[0].result.contains("S3cret"), "{}", out[0].result);
        assert!(out[0].result.chars().count() <= 120);
    }

    #[test]
    fn unmasked_values_and_secret_named_keys_in_results() {
        // A plain value that stays in the args stays in the result.
        let out = from_run_steps(&[json!({
            "action": "fill",
            "args": {"element_id": "3", "value": "hello"},
            "result": "ok（值=hello）"
        })]);
        assert_eq!(out[0].result, "ok（值=hello）");

        // A secret-named key is masked whole in the args — and wherever its
        // value shows up in the result.
        let out = from_run_steps(&[json!({
            "action": "evaluate",
            "args": {"password": "hunter2hunter"},
            "result": "error: auth failed for hunter2hunter"
        })]);
        assert_eq!(out[0].args["password"], json!("***"));
        assert_eq!(out[0].result, "error: auth failed for ***");
    }

    #[test]
    fn a_result_echoing_a_scrubbed_url_is_scrubbed() {
        let out = from_run_steps(&[json!({
            "action": "navigate",
            "args": {"url": "https://x.test/reset?token=abc123XY&next=/home"},
            "result": "ok（页面跳转）→ https://x.test/reset?token=abc123XY&next=/home"
        })]);
        assert_eq!(
            out[0].args["url"],
            json!("https://x.test/reset?token=***&next=/home")
        );
        assert_eq!(
            out[0].result,
            "ok（页面跳转）→ https://x.test/reset?token=***&next=/home"
        );
    }

    #[test]
    fn an_empty_masked_value_cannot_wreck_the_result() {
        // An empty `value` on a credential field is masked like any other;
        // used as a replacement needle it would match between every char.
        let out = from_run_steps(&[json!({
            "action": "fill",
            "args": {"selector": "#password", "value": ""},
            "result": "ok（值=）"
        })]);
        assert_eq!(out[0].args["value"], json!("***"));
        assert_eq!(out[0].result, "ok（值=）");
    }

    // --- upsert identity -----------------------------------------------------

    fn procedure(id: &str, name: &str, host: &str) -> Procedure {
        Procedure {
            id: id.into(),
            name: name.into(),
            host: host.into(),
            description: String::new(),
            steps: Vec::new(),
            created_at: 0,
        }
    }

    #[test]
    fn upsert_replaces_the_same_name_on_the_same_host_only() {
        // Two sites each learned a "login": saving one again must not delete
        // the other (it used to be replaced by every same-named procedure).
        let mut items = vec![
            procedure("a", "login", "a.test"),
            procedure("b", "login", "b.test"),
            procedure("c", "export", "a.test"),
        ];
        upsert_into(&mut items, procedure("a2", "login", "a.test")).expect("valid name");
        let ids: Vec<&str> = items.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            ["a2", "b", "c"],
            "newest first, only a's login replaced"
        );

        // Stored names may carry whitespace from before, and lookups are
        // trimmed: the comparison must be too, or " login " is a second one.
        let mut items = vec![
            procedure("old", "  login  ", "a.test"),
            procedure("b", "login", "b.test"),
        ];
        upsert_into(&mut items, procedure("new", " login ", " A.TEST ")).expect("valid name");
        let ids: Vec<&str> = items.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["new", "b"]);
        assert_eq!(
            items[0].name, "login",
            "stored trimmed, as read_procedure looks it up"
        );
    }

    #[test]
    fn upsert_without_a_name_adds_nothing() {
        let mut items = vec![procedure("a", "login", "a.test")];
        assert!(upsert_into(&mut items, procedure("x", "   ", "a.test")).is_err());
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn short_credential_value_echo_masked_without_global_mojibake() {
        let out = from_run_steps(&[json!({
            "action": "fill",
            "args": {"selector": "#otp", "value": "7k"},
            "result": "ok（DOM 变化，值=7k，真实点击） pin=7k also"
        })]);
        assert_eq!(out[0].args["value"], json!("***"));
        assert_eq!(
            out[0].result, "ok（DOM 变化，值=***，真实点击） pin=7k also",
            "only the 值= segment is masked; short values never mangle the rest of the line"
        );
    }

    #[test]
    fn long_api_token_on_text_field_masks_echo_and_57_char_prefix() {
        let token = format!(
            "sk-live-{}",
            "Ab9Cd8Ef7Gh6Ij5Kl4Mn3Op2Qr1St0UvWxYz".repeat(3)
        );
        assert!(token.len() > 100);
        let prefix57: String = token.chars().take(57).collect();
        let out = from_run_steps(&[json!({
            "action": "type",
            "args": {"selector": "#apiKey", "type": "text", "value": token.clone()},
            "result": format!("ok（值={token}） trace={prefix57}")
        })]);
        assert_eq!(out[0].args["value"], json!("***"));
        assert!(!out[0].result.contains(&token), "{}", out[0].result);
        assert!(!out[0].result.contains(&prefix57), "{}", out[0].result);
        assert_eq!(out[0].result, "ok（值=***） trace=***");
    }

    #[test]
    fn mask_value_echo_segment_handles_delimiters_and_empty_segments() {
        assert_eq!(
            mask_value_echo_segment("ok（DOM 变化，值=summer2024，真实点击）", None),
            "ok（DOM 变化，值=***，真实点击）"
        );
        assert_eq!(
            mask_value_echo_segment("ok（值=abc）", None),
            "ok（值=***）"
        );
        assert_eq!(mask_value_echo_segment("ok(值=abc)", None), "ok(值=***)");
        assert_eq!(mask_value_echo_segment("ok（值=abc", None), "ok（值=***");
        assert_eq!(mask_value_echo_segment("ok（值=", None), "ok（值=");
        assert_eq!(mask_value_echo_segment("ok（值=）", None), "ok（值=）");
        assert_eq!(
            mask_value_echo_segment("no echo here", None),
            "no echo here"
        );
    }

    #[test]
    fn secret_containing_result_delimiter_is_fully_masked_in_echo() {
        // "Pass)word123" contains ')' (a formatter delimiter): the echo must
        // still be masked by the known value length, not cut at the delimiter.
        let out = from_run_steps(&[json!({
            "action": "fill",
            "args": {"selector": "#password", "value": "Pass)word123"},
            "result": "ok（DOM 变化，值=Pass)word123，真实点击）"
        })]);
        assert_eq!(out[0].result, "ok（DOM 变化，值=***，真实点击）");
        assert!(!out[0].result.contains("word123"));
        assert!(!out[0].result.contains("Pass)"));
    }

    #[test]
    fn legacy_summary_and_string_args_never_persist_raw_fill_secrets() {
        let out = from_run_steps(&[json!({
            "action": "fill",
            "args": {"summary": "{\"value\":\"SuperSecret1\"}"},
            "result": "ok"
        })]);
        assert_eq!(out[0].args["summary"], json!("***"));
        assert!(!serde_json::to_string(&out[0].args)
            .unwrap()
            .contains("SuperSecret1"));

        let out_str = from_run_steps(&[json!({
            "action": "type",
            "args": "{\"value\":\"SuperSecret1\"}",
            "result": "ok"
        })]);
        assert_eq!(out_str[0].args, json!("***"));
    }

    #[test]
    fn procedure_storage_caps_fields_args_steps_and_total_bytes() {
        let raw_args = json!({
            "value": "***",
            "k0": "x".repeat(10_000),
            "k1": "y".repeat(10_000),
            "k2": "z".repeat(10_000),
        });
        let capped = cap_args_json_size(&raw_args, STEP_ARGS_MAX_BYTES);
        assert!(serde_json::to_vec(&capped).unwrap().len() <= STEP_ARGS_MAX_BYTES);
        assert_eq!(capped["value"], json!("***"), "masking survives size cap");

        let mut big = procedure("n", "a.test", "  ");
        big.name = "名".repeat(500);
        big.host = format!("  {}  ", "h".repeat(600));
        big.description = "描".repeat(2000);
        big.steps = (0..150)
            .map(|i| ProcedureStep {
                action: format!("fill-{i}-{}", "a".repeat(200)),
                args: json!({
                    "value": "***",
                    "blob": "b".repeat(30_000),
                }),
                result: "r".repeat(1000),
            })
            .collect();

        let mut items = Vec::new();
        upsert_into(&mut items, big).unwrap();
        assert_eq!(items.len(), 1);
        let stored = &items[0];
        assert!(stored.name.chars().count() <= NAME_MAX_CHARS);
        assert!(stored.host.chars().count() <= HOST_MAX_CHARS);
        assert!(stored.description.chars().count() <= DESC_MAX_CHARS);
        assert!(stored.steps.len() <= STEPS_CAP);
        for s in &stored.steps {
            assert!(serde_json::to_vec(&s.args).unwrap().len() <= STEP_ARGS_MAX_BYTES);
            assert!(s.result.chars().count() <= RESULT_MAX_CHARS);
            if s.args.get("value").is_some() {
                assert_eq!(s.args["value"], json!("***"));
            }
        }
        let total = serde_json::to_vec(stored).unwrap().len();
        assert!(
            total <= PROC_MAX_BYTES,
            "one procedure must stay within {PROC_MAX_BYTES} bytes, got {total}"
        );

        // End-to-end from_run_steps also masks before capping so oversized args
        // still store `***` and never the raw secret.
        let secret_val = "Tok9Secret".repeat(100);
        let run_steps = vec![json!({
            "action": "fill",
            "args": {"selector": "#password", "value": secret_val, "pad": "p".repeat(50_000)},
            "result": format!("ok（值={secret_val}）")
        })];
        let mut p2 = procedure("flow", "a.test", "");
        p2.steps = from_run_steps(&run_steps);
        upsert_into(&mut items, p2).unwrap();
        let s = &items[0].steps[0];
        assert_eq!(s.args["value"], json!("***"));
        assert!(!serde_json::to_string(&items[0])
            .unwrap()
            .contains("Tok9Secret"));
    }
}
