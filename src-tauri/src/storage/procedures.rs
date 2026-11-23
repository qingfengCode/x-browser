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

pub fn load(app: &AppHandle) -> Vec<Procedure> {
    let Some(store) = open_store(app) else {
        return Vec::new();
    };
    let Some(raw) = store.get(KEY) else {
        return Vec::new();
    };
    match serde_json::from_value::<Vec<Procedure>>(raw.clone()) {
        Ok(items) => items,
        Err(e) => {
            super::backup_corrupt_value(&store, KEY, raw, "procedures");
            log::error!("procedures parse failed: {e}");
            Vec::new()
        }
    }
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

/// Upsert a procedure by name (engine-side; called by the save_procedure tool).
pub fn upsert(app: &AppHandle, proc_: Procedure) -> Result<(), String> {
    let name = proc_.name.trim().to_string();
    if name.is_empty() {
        return Err("procedure name is required".into());
    }
    let _guard = STORE_WRITE_LOCK.lock();
    let mut items = load(app);
    items.retain(|p| p.name != name);
    items.insert(0, proc_);
    items.truncate(CAP);
    save(app, &items)
}

/// All procedures (UI listing).
#[tauri::command]
pub fn list_procedures(app: AppHandle) -> Result<Vec<Procedure>, crate::error::AppError> {
    Ok(load(&app))
}

/// Delete a procedure by id.
#[tauri::command]
pub fn delete_procedure(app: AppHandle, id: String) -> Result<(), crate::error::AppError> {
    let _guard = STORE_WRITE_LOCK.lock();
    let items = load(&app);
    let filtered: Vec<_> = items.into_iter().filter(|p| p.id != id).collect();
    save(&app, &filtered).map_err(crate::error::AppError::from)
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
fn key_is_secret(k: &str) -> bool {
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
fn mask_args(action: &str, args: &mut serde_json::Value) {
    let Some(obj) = args.as_object_mut() else {
        return;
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
            obj.insert("value".into(), masked);
        }
    }
    // Defensive RECURSIVE sweep (nested objects included) for any secret-named
    // key a tool introduces, plus URL query-param scrubbing.
    mask_secret_keys(args);
}

/// Walk a JSON value: keys that name a secret are replaced WHOLE with ***,
/// and `url`/`href` strings have secret-named query params scrubbed.
fn mask_secret_keys(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(obj) => {
            for (k, val) in obj.iter_mut() {
                if key_is_secret(k) {
                    *val = serde_json::json!("***");
                } else if k == "url" || k == "href" {
                    if let Some(s) = val.as_str().map(|s| s.to_string()) {
                        *val = serde_json::Value::String(scrub_url_secrets(&s));
                    }
                } else {
                    mask_secret_keys(val);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for it in items.iter_mut() {
                mask_secret_keys(it);
            }
        }
        _ => {}
    }
}

/// Replace the value of secret-named query parameters in a URL with ***.
fn scrub_url_secrets(url: &str) -> String {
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
        // One-line the result so a replayed procedure stays prompt-sized.
        let result = s
            .get("result")
            .and_then(|r| r.as_str())
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect::<String>();
        let mut args = s.get("args").cloned().unwrap_or(serde_json::Value::Null);
        mask_args(action, &mut args);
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
}
