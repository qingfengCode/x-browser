//! Learned procedures (phase 3.5) — a successful run's action trajectory,
//! saved as a named, re-readable flow.
//!
//! The agent explores a site once (login, export, checkout…), then
//! `save_procedure(name)` captures the step trajectory. Future runs
//! `list_procedures()` / `read_procedure(name)` and follow the proven path
//! instead of re-exploring — exploration once, reuse forever.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use super::open_store;

const KEY: &str = "procedures";
const CAP: usize = 100;
const STEPS_CAP: usize = 80;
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
    let store = open_store(app).ok_or("store unavailable")?;
    // A serialization failure must ABORT the save: storing Value::Null (the
    // old `unwrap_or_default`) and flushing it would make every later load
    // parse-fail → default → the next write wipes the whole list.
    let value = serde_json::to_value(items).map_err(|e| e.to_string())?;
    store.set(KEY, value);
    store.save().map_err(|e| e.to_string())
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
    next.name = next.name.trim().to_string();
    next.host = next.host.trim().to_string();
    if next.name.is_empty() {
        return Err("procedure name is required".into());
    }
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
pub(super) fn key_is_secret(k: &str) -> bool {
    let kl = k.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "pwd",
        "secret",
        "token",
        "apikey",
        "api_key",
        "验证码",
        "密码",
    ]
    .iter()
    .any(|s| kl.contains(s))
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
        _ => None,
    }
}

/// Mask secret-bearing argument maps in place, RECURSIVELY:
/// - `fill`/`type` values are masked when the action targets a credential
///   field (element id/selector names one) or the value looks like a secret;
/// - any key that names a secret is masked WHOLE, regardless of its value's
///   shape or type;
/// - `url`/`href` values lose query params that name secrets (magic-login
///   links like `.../reset?token=abc123` persisted verbatim leak the token).
///
/// Returns the string values it replaced wholesale with `***`, so a caller
/// can keep them out of other text derived from the same args — the step
/// result echoes what was typed (see `from_run_steps`).
fn mask_args(action: &str, args: &mut serde_json::Value) -> Vec<String> {
    let mut hidden = Vec::new();
    let Some(obj) = args.as_object_mut() else {
        return hidden;
    };
    if matches!(action, "fill" | "type") {
        let target = obj
            .get("element_id")
            .or_else(|| obj.get("selector"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let credential_field = selector_suggests_credential(target);
        if let Some(masked) = obj
            .get("value")
            .and_then(|v| mask_value(v, credential_field))
        {
            // Never an empty string: there is nothing to hide, and text
            // replacement with an empty needle matches everywhere.
            hidden.extend(
                obj.get("value")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            );
            obj.insert("value".into(), masked);
        }
    }
    // Defensive RECURSIVE sweep (nested objects included) for any secret-named
    // key a tool introduces, plus URL query-param scrubbing.
    mask_secret_keys(args, &mut hidden);
    hidden
}

/// Walk a JSON value: keys that name a secret are replaced WHOLE with ***
/// (their string value appended to `hidden`), and `url`/`href` strings have
/// secret-named query params scrubbed.
fn mask_secret_keys(v: &mut serde_json::Value, hidden: &mut Vec<String>) {
    match v {
        serde_json::Value::Object(obj) => {
            for (k, val) in obj.iter_mut() {
                if key_is_secret(k) {
                    hidden.extend(val.as_str().filter(|s| !s.is_empty()).map(str::to_string));
                    *val = serde_json::json!("***");
                } else if k == "url" || k == "href" {
                    if let Some(s) = val.as_str().map(|s| s.to_string()) {
                        *val = serde_json::Value::String(scrub_url_secrets(&s));
                    }
                } else {
                    mask_secret_keys(val, hidden);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for it in items.iter_mut() {
                mask_secret_keys(it, hidden);
            }
        }
        _ => {}
    }
}

/// Replace the value of secret-named query parameters in a URL with ***.
pub(super) fn scrub_url_secrets(url: &str) -> String {
    if !url.contains('?') && !url.contains('#') {
        return url.to_string();
    }
    let mut out = url.to_string();
    for name in [
        "token",
        "password",
        "passwd",
        "secret",
        "apikey",
        "api_key",
        "access_token",
        "auth",
    ] {
        // Cheap, layout-preserving scrub: find `name=` in the query part and
        // blank everything up to the next & / # / end. `lower` is recomputed
        // from the CURRENT `out` every iteration: `out` is rewritten by each
        // replacement, so a snapshot taken up front desynced the indices —
        // slicing panicked on short secrets at the URL end and spliced `***`
        // at wrong offsets (leaking the head of later secrets).
        let needle = format!("{}=", name);
        let mut search_from = 0usize;
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(rel) = lower[search_from..].find(&needle) else {
                break;
            };
            let start = search_from + rel + needle.len();
            // Only match a standalone param name (preceded by ? & # or ;).
            let prev = lower[..search_from + rel]
                .chars()
                .next_back()
                .unwrap_or('?');
            if matches!(prev, '?' | '&' | '#' | ';') {
                let rest = &out[start..];
                let end = rest
                    .find(['&', '#'])
                    .map(|i| start + i)
                    .unwrap_or(out.len());
                // Keep params after this one intact.
                let tail = out[end..].to_string();
                out = format!("{}***{}", &out[..start], tail);
                // Skip past the inserted "***" (the new out keeps everything
                // before `start` unchanged, so start+3 is always in bounds).
                search_from = start + 3;
            } else {
                search_from = search_from + rel + 1;
            }
        }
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
fn scrub_result(result: &str, hidden: &[String]) -> String {
    let mut line = result.lines().next().unwrap_or("").to_string();
    for secret in hidden {
        line = line.replace(secret.as_str(), "***");
    }
    scrub_url_secrets(&line).chars().take(RESULT_MAX_CHARS).collect()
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
        let hidden = mask_args(action, &mut args);
        // One line so a replayed procedure stays prompt-sized.
        let result = s
            .get("result")
            .and_then(|r| r.as_str())
            .map(|r| scrub_result(r, &hidden))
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
        assert_eq!(
            args["url"],
            json!("https://x.test/?token=***&token=***")
        );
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
        assert_eq!(ids, ["a2", "b", "c"], "newest first, only a's login replaced");

        // Stored names may carry whitespace from before, and lookups are
        // trimmed: the comparison must be too, or " login " is a second one.
        let mut items = vec![
            procedure("old", "  login  ", "a.test"),
            procedure("b", "login", "b.test"),
        ];
        upsert_into(&mut items, procedure("new", " login ", " A.TEST ")).expect("valid name");
        let ids: Vec<&str> = items.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["new", "b"]);
        assert_eq!(items[0].name, "login", "stored trimmed, as read_procedure looks it up");
    }

    #[test]
    fn upsert_without_a_name_adds_nothing() {
        let mut items = vec![procedure("a", "login", "a.test")];
        assert!(upsert_into(&mut items, procedure("x", "   ", "a.test")).is_err());
        assert_eq!(items.len(), 1);
    }
}
