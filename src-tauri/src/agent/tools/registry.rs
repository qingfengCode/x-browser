//! The tool registry — the single source of truth for the agent tool catalog.
//!
//! Every fact about a tool lives in ONE [`ToolSpec`] entry here, and every
//! consumer derives from it:
//!
//! - `llm::tools::all_tools()` — the schema catalog offered to the model
//! - `scenes::scene_spec` — per-scene whitelists (`scenes` field)
//! - `modes::full_interactive_names()` — the chat modes' shared base
//!   (Agent-scene members minus the meta bookkeeping group)
//! - `tools::execute_tool` — dispatch routing (`group` field)
//! - the confirmation gate (`confirm` field), the plan-mode read-only
//!   allowlist (`plan_readonly`) and the parallel-read batcher
//!   (`parallel_safe`)
//! - `mcp::server::tool_names()` — the external MCP surface (`mcp` field
//!   maps agent names to their MCP counterparts; MCP-only tools are listed
//!   in [`MCP_ONLY_TOOLS`])
//!
//! Before this registry the same tool was listed in up to six hand-maintained
//! places (schema catalog, dispatch groups, six scene whitelists, the chat
//! modes' base list, two policy lists, the MCP name array) — a typo in any one
//! silently dropped or mis-gated the tool at runtime. The snapshot tests at
//! the bottom lock today's exact memberships so a port error or a future edit
//! cannot change behavior unnoticed.
//!
//! Adding a tool: append one entry here (catalog order = model-visible
//! order), implement it in the group module, and — if it should be callable
//! over MCP — add the `#[tool]` handler plus the `mcp` mapping. The router
//! test in `mcp/tools.rs` then forces the MCP surface to match.

use std::sync::LazyLock;

use serde_json::{json, Value};

use crate::agent::scenes::Scene;

/// Which tool-group module implements (dispatches) the tool. `Finish` marks
/// loop-intercepted tools (`done`) that no group ever executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Interaction,
    Observe,
    Tabs,
    Net,
    Files,
    Meta,
    Finish,
}

/// How the confirmation gate treats the tool (see `tools::execute_tool`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Confirm {
    /// Read-only / bookkeeping: never confirmed.
    ReadOnly,
    /// Confirmed under the scene's blanket `require_confirmation`.
    Scene,
    /// The tool arm implements its own gating (danger keywords, always-confirm).
    Custom,
}

/// One tool's complete declaration.
pub(crate) struct ToolSpec {
    pub name: &'static str,
    pub desc: &'static str,
    pub params: Value,
    pub group: Group,
    pub confirm: Confirm,
    pub scenes: &'static [Scene],
    /// Allowed while the run is in plan mode (read-only allowlist semantics).
    pub plan_readonly: bool,
    /// May join a concurrent read-only batch (`execute_readonly_batch`).
    pub parallel_safe: bool,
    /// Counterpart name on the external MCP surface, if exposed there.
    pub mcp: Option<&'static str>,
}

static REGISTRY: LazyLock<Vec<ToolSpec>> = LazyLock::new(build_registry);

fn build_registry() -> Vec<ToolSpec> {
    #[allow(clippy::too_many_arguments)] // one flat row per tool — mirrors the registry table
    let s = |name: &'static str,
             group: Group,
             confirm: Confirm,
             scenes: &'static [Scene],
             plan_readonly: bool,
             parallel_safe: bool,
             mcp: Option<&'static str>,
             desc: &'static str,
             params: Value|
     -> ToolSpec {
        ToolSpec {
            name,
            desc,
            params,
            group,
            confirm,
            scenes,
            plan_readonly,
            parallel_safe,
            mcp,
        }
    };
    // Shared coordinate contract of the real-mouse tools. The engine converts
    // PAGE coordinates (it subtracts the page scroll and rejects points
    // outside the viewport), but `screenshot` advertises the elements'
    // viewport `vx`/`vy` as mapping 1:1 onto the image — and the mouse tools'
    // descriptions used to say "coordinates come from the element list /
    // screenshot", so a model reading the screenshot fed in viewport pixels
    // and every click on a scrolled page was rejected or landed on the wrong
    // element.
    macro_rules! mouse_desc {
        ($head:literal) => {
            concat!(
                $head,
                " Coordinates are PAGE coordinates in CSS px: the `x`/`y` fields of an element in ",
                "get_state()/locate_element()/zoom_region() (its top-left corner, already ",
                "scroll-adjusted; add half of `width`/`height` to aim at its center). Do NOT use the ",
                "screenshot's viewport `vx`/`vy` or pixels measured on the image — those are ",
                "viewport-relative, and on a scrolled page the engine rejects or misplaces them. ",
                "Re-read the element list right before acting: scrolling shifts page coordinates."
            )
        };
    }
    vec![
        // --- generic interaction ---
        s("click", Group::Interaction, Confirm::Custom,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, Some("click_element"),
          "Click an interactive element by its numeric id from get_state()'s element list. The result reports observable effects (urlChanged/focused/targetGone) so you can confirm the click actually worked. If it reports 'not found', the page changed — call get_state() for fresh ids before retrying (do NOT blindly re-click old ids).",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"],"description":"The stable numeric id from get_state()'s elements list." } },"required":["element_id"] })),
        s("fill", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, Some("fill_element"),
          "Type text into an input element (input/textarea/search), identified by its numeric id. If it reports 'not found', the page changed — call get_state() for fresh ids first.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] }, "value":{ "type":"string","description":"The text to type." } },"required":["element_id","value"] })),
        s("select_option", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, Some("select_option"),
          "Choose an option in a <select> dropdown. Match by `value` first, or by the option's visible text via `label` (labels often differ from values, e.g. \"United States\" vs \"us\").",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] }, "value":{ "type":"string","description":"The option's value attribute." }, "label":{ "type":"string","description":"The option's visible text (matched when value fails)." } },"required":["element_id"] })),
        s("press_key", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, Some("press_key"),
          "Dispatch a key event (e.g. 'Enter', 'Escape') on the focused element.",
          json!({ "type":"object","properties":{ "key":{ "type":"string" } },"required":["key"] })),
        s("type", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, None,
          "Type text into an input ONE CHARACTER AT A TIME (keydown/keypress/input/keyup per char). Use this instead of fill when the page reacts to keystrokes: search autocompletes, suggestion dropdowns, masked/validated inputs, or inputs where fill produced no effect.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] }, "value":{ "type":"string","description":"The text to type." } },"required":["element_id","value"] })),
        s("scroll", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, false, Some("scroll"),
          "Scroll the page up or down by most of a viewport.",
          json!({ "type":"object","properties":{ "direction":{ "type":"string","enum":["up","down"] } },"required":["direction"] })),
        s("scroll_element", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], true, false, None,
          "Scroll an inner scroll container (modal, chat pane, overflow box) by a pixel amount. `dy` positive scrolls down.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"],"description":"Id of the scroll container from the page state." }, "dy":{ "type":"number","description":"Vertical pixels to scroll (positive = down)." }, "dx":{ "type":"number","description":"Horizontal pixels to scroll (optional)." } },"required":["element_id","dy"] })),
        s("navigate", Group::Tabs, Confirm::Custom,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Crawler, Scene::Analytics], true, false, Some("navigate"),
          "Navigate the active tab to a URL or search query. Payment / destructive URLs and `file:` URLs (local files, readable by every later extract) always ask the user to confirm.",
          json!({ "type":"object","properties":{ "input":{ "type":"string" } },"required":["input"] })),
        // --- extraction ---
        s("extract", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Analytics], true, true, Some("extract_text"),
          "Return the main article text of the current page.",
          json!({ "type":"object","properties":{} })),
        s("extract_all", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, true, Some("extract_all"),
          "Extract a list of records from a list page. `fields` maps output keys to {selector, attr?} resolved per element matching `selector`.",
          json!({ "type":"object","properties":{ "selector":{ "type":"string","description":"CSS selector for each record container." }, "fields":{ "type":"object","description":"Map of output key -> {selector, attr?}." } },"required":["selector","fields"] })),
        s("extract_table", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Crawler, Scene::Analytics], true, true, Some("extract_table"),
          "Extract an HTML <table> to {headers, rows}. Optional selector defaults to the first table.",
          json!({ "type":"object","properties":{ "selector":{ "type":"string" } } })),
        s("extract_links", Group::Observe, Confirm::ReadOnly,
          &[Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler], true, true, Some("extract_links"),
          "Extract all links on the page (optionally scoped by a selector) as [{text, href}].",
          json!({ "type":"object","properties":{ "selector":{ "type":"string" } } })),
        s("get_state", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, true, Some("get_page_state"),
          "Return the compact page state: url, title, visible text, the list of interactive elements (each with a numeric id), a `regions` layout skeleton (landmarks like banner/navigation/main/form, each with regionId + rect), and a structured `changes` diff since the last call (elements added/removed/attr changes). If a CAPTCHA / bot challenge is detected, an `obstacles` field lists it — STOP and ask the user for help instead of clicking it. Element ids are stable across scrolls and small re-renders; elements carry a `region` field (zoom_region(region_id) lists ALL elements of one region, bypassing the cap) and form controls carry a `label` field (their associated <label> text). Re-call this whenever an action reports 'not found'.",
          json!({ "type":"object","properties":{} })),
        s("find_element", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Crawler], true, false, Some("find_element"),
          "Locate an element ANYWHERE on the page by description, auto-scrolling to scan it like a human: it indexes → searches (`by`: text/role/selector) → scrolls one viewport → searches again, covering the whole page including below-the-fold and lazy-loaded content. On success the target is scrolled into view and returned with its CURRENT id, ready for click/fill. Use this when locate_element/get_state can't see the target (long pages, virtual lists).",
          json!({ "type":"object","properties":{
            "query":{ "type":"string","description":"Search text, role/tag name, or CSS selector depending on `by`." },
            "by":{ "type":"string","enum":["text","role","selector"],"description":"Match mode, default text." },
            "timeout":{ "type":"number","description":format!("ms to keep scanning, default 10000 (max {}).", super::observe::FIND_ELEMENT_MAX_TIMEOUT_MS) }
          },"required":["query"] })),
        s("zoom_region", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Crawler], true, true, Some("zoom_region"),
          "List ALL interactive elements inside one layout region from get_state()'s `regions` skeleton — bypassing the global element cap, so huge lists/tables/feeds inside a region are fully enumerated. Every returned element has a usable numeric id and page/viewport coordinates.",
          json!({ "type":"object","properties":{ "region_id":{ "type":"string","description":"Region id like 'r3' from get_state()'s regions list." } },"required":["region_id"] })),
        s("dismiss_overlay", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, Some("dismiss_overlay"),
          "Detect and close blocking overlays — cookie banners, consent walls, newsletter modals, notification popups — by clicking their accept/close/reject control (supports EN + 中文 patterns). Call this FIRST when get_state()/click() reports elements 'covered' by a banner, instead of hunting for the close button manually. Returns what was clicked and whether overlays remain. It clicks real page controls (possibly an 'accept all cookies' write), so it is NOT available in plan mode.",
          json!({ "type":"object","properties":{} })),
        s("search", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, Some("search_page"),
          "Type a query into the page's search box and submit it (locates the search box by type/name/placeholder/aria-label heuristics EN+中文, fills it, presses Enter, then waits for results to settle). One call replaces the locate → fill → press_key → wait sequence. Falls back with an error telling you to fill manually when no search box matches. It submits input to the page, so it is NOT available in plan mode.",
          json!({ "type":"object","properties":{ "query":{ "type":"string","description":"The search text to type and submit." } },"required":["query"] })),
        s("fill_secret", Group::Interaction, Confirm::Custom,
          &[Scene::Generic, Scene::Agent], false, false, None,
          "Fill a password/secret into an input WITHOUT the secret ever entering your context: the value is fetched from the OS credential vault (Windows Credential Manager) by name and injected directly into the element. Use this for login forms — never ask the user for a password in chat, never type passwords with fill/type. Credentials are managed by the user in Settings.",
          json!({ "type":"object","properties":{
            "element_id":{ "type":["string","number"],"description":"Id of the password/secret input." },
            "credential":{ "type":"string","description":"Credential name (e.g. 'github.com:login'), saved by the user in Settings." }
          },"required":["element_id","credential"] })),
        s("set_humanize", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent], false, false, None,
          "Set the behavioral-realism level for REAL OS-level input (mouse trajectories, typing rhythm, click jitter): 'off' deterministic, 'fast' light jitter, 'balanced' realistic human-like timing with rare typos (default), 'paranoid' wide randomized delays for strongly protected sites. Applies to human-mode tools (mouse_click, type_text, ...) and the real-input fallbacks.",
          json!({ "type":"object","properties":{ "level":{ "type":"string","enum":["off","fast","balanced","paranoid"] } },"required":["level"] })),
        s("get_request_detail", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test], true, true, Some("get_request_detail"),
          "Full detail for ONE network request by its id (the `rid` field, e.g. \"n17\", from get_network_requests / get_state): method, url, status, duration, REQUEST body, and RESPONSE body (captured for text/JSON/XML responses, truncated at 12k chars). The definitive way to debug API-driven pages — see exactly what the site sent and received.",
          json!({ "type":"object","properties":{ "request_id":{ "type":"string","description":"Request id like 'n17'." } },"required":["request_id"] })),
        s("get_cookies", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent], true, true, None,
          "Read the browser's REAL cookie jar for the current tab's URL (or a given `url`) — includes HttpOnly and Secure cookies that document.cookie cannot see. Use to verify login state / which cookies exist. Cookie VALUES are redacted so credentials never enter your context; to send the real session with a request, use curl with use_cookies: true (the user confirms it).",
          json!({ "type":"object","properties":{ "url":{ "type":"string","description":"URL whose cookies to read; defaults to the current tab's URL." } } })),
        s("clear_site_data", Group::Net, Confirm::Scene,
          &[Scene::Generic, Scene::Agent], false, false, Some("clear_site_data"),
          "Clear the CURRENT site's stored data (like the DevTools Storage panel's 'Clear site data'): localStorage, sessionStorage, IndexedDB, Cache Storage, service workers, and the site's cookies. Call this to reset a site so a flow re-tests from a clean state (no stale login, no cached state). With `all: true`, clears the WHOLE browser profile — HTTP cache, every origin's storage, and all cookies (logs the user out of every site); `all: true` ALWAYS asks the user to confirm, whatever the scene's policy. After clearing, call navigate/reload to reload the page fresh.",
          json!({ "type":"object","properties":{
            "url":{ "type":"string","description":"Site URL whose cookies to clear; defaults to the current tab's URL." },
            "all":{ "type":"boolean","description":"true to clear the whole profile (HTTP cache + all origins + all cookies); false (default) clears only the current site." }
          } })),
        s("download", Group::Net, Confirm::Custom,
          &[Scene::Generic, Scene::Agent], false, false, Some("download"),
          "Download an http(s) URL to the system Downloads/X-Browser folder (your OS Downloads directory under a X-Browser subfolder, not AppData; streaming to a temporary .part file that is renamed on completion). Carries the current tab's cookies so authenticated downloads work (asks for confirmation first). Returns the full saved path and byte count. list_downloads() lists this same folder.",
          json!({ "type":"object","properties":{
            "url":{ "type":"string","description":"Full URL to download." },
            "filename":{ "type":"string","description":"Target file name (defaults to the URL's last segment)." }
          },"required":["url"] })),
        s("list_downloads", Group::Net, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent], true, true, Some("list_downloads"),
          "List completed files in the system Downloads/X-Browser folder (the same folder download() writes to; partial .part downloads are excluded), most recent first (up to 60).",
          json!({ "type":"object","properties":{} })),
        s("remember_site", Group::Files, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, None,
          "Save a durable note about the CURRENT site for future tasks — e.g. remember_site('login', '登录按钮在 header 右上角，id 通常在 20-30 附近') or remember_site('list', '商品列表是虚拟滚动，需逐屏 scroll+extract'). Notes are keyed by site host, injected into every future run's context on this site, and shared across all scenes. NEVER store secrets here — no passwords, tokens, cookies, session ids or API keys: the note is replayed into the model's context on every later run. Use fill_secret for credentials. Call this whenever you learn something non-obvious about a site.",
          json!({ "type":"object","properties":{
            "key":{ "type":"string","description":"Short note key, e.g. 'login', 'search', 'pitfall'." },
            "value":{ "type":"string","description":"The knowledge to remember." }
          },"required":["key","value"] })),
        s("save_procedure", Group::Files, Confirm::Scene,
          &[Scene::Generic], false, false, None,
          "Capture THIS run's action trajectory (everything you did so far in this task) as a named re-playable guide. Call it right after a multi-step sequence worked (login flow, export flow, checkout…). Future tasks on this site read_procedure(name) and follow the proven path instead of re-exploring — exploration once, reuse forever.",
          json!({ "type":"object","properties":{
            "name":{ "type":"string","description":"Short unique procedure name, e.g. 'github-login' or 'export-orders'." },
            "description":{ "type":"string","description":"What this procedure accomplishes (one line)." }
          },"required":["name"] })),
        s("list_procedures", Group::Files, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test], true, true, None,
          "List saved procedures (name | site | step count | description). Check this at task start on a familiar site — a proven path may already exist.",
          json!({ "type":"object","properties":{} })),
        s("read_procedure", Group::Files, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test], true, true, None,
          "Read one saved procedure's full step-by-step guide (tool calls + args + what each step achieved). Follow it as a guide — re-resolve element ids with locate_element/get_state since they shift between sessions.",
          json!({ "type":"object","properties":{ "name":{ "type":"string","description":"Procedure name from list_procedures()." } },"required":["name"] })),
        // --- waiting ---
        s("wait_for_selector", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Crawler], true, true, Some("wait_for_selector"),
          "Wait until a CSS selector reaches a given state on the page. `state` ∈ attached (in DOM), visible (default), hidden (attached but hidden), detached (absent). Use for lazy-rendered content, loading spinners, and animations that remove elements.",
          json!({ "type":"object","properties":{ "selector":{ "type":"string" }, "timeout":{ "type":"number","description":"ms, default 8000" }, "state":{ "type":"string","enum":["attached","visible","hidden","detached"],"description":"Element state to wait for, default visible." } },"required":["selector"] })),
        s("wait_for_load", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, true, Some("wait_for_load"),
          "Wait for the page to finish loading / settle.",
          json!({ "type":"object","properties":{ "timeout":{ "type":"number","description":"ms, default 15000" } } })),
        s("wait_for_url", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Crawler], true, true, None,
          "Wait until the page URL contains a substring (handles SPA navigations that never fire a full load). Returns {matched, url}.",
          json!({ "type":"object","properties":{ "url_substring":{ "type":"string","description":"Substring the URL must contain (e.g. '/cart' or 'example.com')." }, "timeout":{ "type":"number","description":"ms, default 10000" } },"required":["url_substring"] })),
        s("wait_for_text", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, true, Some("wait_for_text"),
          "Wait until the page's visible text contains `text` (case-insensitive). Use when the outcome of an action surfaces as TEXT — an error message, a success toast, an updated price — rather than as a DOM node wait_for_selector can target. Returns {found, text}.",
          json!({ "type":"object","properties":{ "text":{ "type":"string","description":"Substring the visible page text must contain." }, "timeout":{ "type":"number","description":"ms, default 10000" } },"required":["text"] })),
        s("wait_for_network_idle", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, true, Some("wait_for_network_idle"),
          "Wait until tracked network activity settles: no fetch/XHR requests or response bodies in flight and no fetch/XHR completion or Resource Timing completion within `quiet_ms` (default 800). Scope is fetch/XHR plus Resource Timing completions — `trackedSubresources` is false and slow image/script/stylesheet downloads may still be running. Returns {idle, pending, scope, trackedSubresources}.",
          json!({ "type":"object","properties":{ "timeout":{ "type":"number","description":"ms, default 15000" }, "quiet_ms":{ "type":"number","description":"Idle window in ms, default 800" } } })),
        s("locate_element", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security], true, true, Some("locate_element"),
          "Search the CURRENT page element index for elements matching `query`: by text/name substring (`by`: \"text\", default), exact role/tag/type (`by`: \"role\", e.g. \"button\", \"checkbox\", \"select\"), or CSS selector (`by`: \"selector\"). Returns up to 20 candidates with their CURRENT ids. Use this to resolve an element id from a description when the get_state() list is stale or too large — never guess ids from an old list.",
          json!({ "type":"object","properties":{ "query":{ "type":"string","description":"Search text, role/tag name, or CSS selector depending on `by`." }, "by":{ "type":"string","enum":["text","role","selector"],"description":"Match mode, default text." } },"required":["query"] })),
        // --- test / security ---
        s("assert", Group::Observe, Confirm::ReadOnly,
          &[Scene::Test], true, true, None,
          "Record a test assertion. `condition` is a short natural-language statement of what should be true; `actual` is the observed value if you can read it. When BOTH `expected` and `actual` are present the engine compares them (`actual` must contain `expected`) and reports PASS or FAIL; otherwise the assertion is recorded as UNVERIFIED — it is never counted as a pass, so read the real page state (get_state / check) instead of asserting from memory.",
          json!({ "type":"object","properties":{ "condition":{ "type":"string" }, "expected":{ "type":"string" }, "actual":{ "type":"string" } },"required":["condition"] })),
        s("check", Group::Observe, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, None,
          "Verify a condition IN THE PAGE: evaluates a JavaScript expression and returns {passed, value}. `expression` must be truthy for PASS (e.g. \"document.querySelector('.cart-count').textContent === '3'\"). Use for real test assertions instead of guessing from memory. NOTE: the expression runs with the page's full privileges — exactly like evaluate(), it can fetch, mutate the DOM or call page APIs — so it is confirmed like any page-changing action under the scene's confirmation policy and is BLOCKED in plan mode. Keep the expression side-effect-free; use evaluate() when you need the effect.",
          json!({ "type":"object","properties":{ "expression":{ "type":"string","description":"A JS expression evaluating to the truthy/falsy result." } },"required":["expression"] })),
        s("screenshot", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, false, Some("screenshot"),
          "Capture a screenshot of the current page and SEE it (the image is attached to your context). Interactive elements are drawn with numbered green frames matching get_state()'s element ids, and their viewport coordinates (vx, vy) map 1:1 onto the image. Use this to visually inspect the page, verify UI rendering, or capture evidence.",
          json!({ "type":"object","properties":{} })),
        // --- advanced interaction ---
        s("hover", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent], false, false, Some("hover_element"),
          "Hover over an element to open dropdown menus, reveal tooltips, or trigger JS hover handlers. The engine verifies the hover had an effect (new elements revealed / aria-expanded flipped); if the synthetic hover shows no effect it automatically retries with a REAL OS-level pointer move, which also triggers CSS :hover styling.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] } },"required":["element_id"] })),
        s("upload_file", Group::Interaction, Confirm::Custom,
          &[Scene::Generic, Scene::Agent], false, false, Some("upload_file"),
          "Upload a file from the local disk into an <input type=file> element by its id. The file is read by the browser and sent to the page as a real File selection.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"],"description":"Id of the file input (hidden file inputs are listed in the page state)." }, "path":{ "type":"string","description":"Absolute local file path to upload (max 20MB)." } },"required":["element_id","path"] })),
        s("drag", Group::Interaction, Confirm::Scene,
          &[Scene::Agent], false, false, None,
          "Drag an element onto another element (HTML5 drag & drop plus pointer-event fallback). Use for sliders, reordering lists, and drag-and-drop UIs.",
          json!({ "type":"object","properties":{ "from_id":{ "type":["string","number"],"description":"Id of the element to drag." }, "to_id":{ "type":["string","number"],"description":"Id of the drop target." } },"required":["from_id","to_id"] })),
        s("get_attrs", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent], true, true, None,
          "Read attributes of an element by its id. Returns a map of attribute name to value.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] }, "attrs":{ "type":"array","items":{ "type":"string" } } },"required":["element_id","attrs"] })),
        s("extract_structured", Group::Observe, Confirm::ReadOnly,
          &[Scene::Agent, Scene::Crawler, Scene::Analytics], true, true, Some("extract_structured"),
          "Extract a single structured record by CSS selector + field map. `fields` maps output keys to {selector, attr?} resolved relative to the selector.",
          json!({ "type":"object","properties":{ "selector":{ "type":"string" }, "fields":{ "type":"object" } },"required":["selector","fields"] })),
        // --- observability (console / network / a11y / dialogs) ---
        s("get_console_messages", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security], true, true, Some("get_console_messages"),
          "Read the page's recent console output (log/info/warn/error/debug) captured since automation started — the fastest way to see WHY a page or script misbehaves. Optionally filter by level ('error' for failures only). Check this after failed actions, form submissions, or any suspicious behavior.",
          json!({ "type":"object","properties":{
            "level":{ "type":"string","enum":["log","info","warn","error","debug"],"description":"Only return messages of this level (empty = all)." },
            "limit":{ "type":"number","description":"Max messages, default 50." }
          } })),
        s("get_network_requests", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security], true, true, Some("get_network_requests"),
          "Read the page's recent network activity (fetch/XHR with HTTP status, plus resource loads) captured since automation started. Each fetch/XHR entry has an `rid` — pass it to get_request_detail() for the request/response BODIES. Filter by URL substring or status code (0 = failed/unfinished). Use to verify API calls, find 404s, or confirm a submission actually reached the server.",
          json!({ "type":"object","properties":{
            "url":{ "type":"string","description":"Only requests whose URL contains this substring." },
            "status":{ "type":"number","description":"Only requests with this HTTP status (0 = failed/unfinished)." },
            "limit":{ "type":"number","description":"Max requests, default 50." }
          } })),
        s("get_aria_snapshot", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security], true, true, Some("get_aria_snapshot"),
          "Return the page's semantic (accessibility) tree: roles + accessible names, with element ids on actionable nodes. Use when you need to reason about page structure, headings, landmarks, or form fields that get_state()'s flat element list hides. Node count is capped (~400).",
          json!({ "type":"object","properties":{ "max_nodes":{ "type":"number","minimum":1,"maximum":5000,"description":"Cap on tree nodes (1-5000), default 400." } } })),
        s("check_accessibility", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security], true, true, Some("check_accessibility"),
          "Run an axe-style accessibility audit over the page (and same-origin iframes): images without alt, controls without accessible names, form fields without labels, duplicate ids, aria-hidden with focusable content. Returns a list of {rule, severity, target, detail}. Use to find and fix accessibility problems.",
          json!({ "type":"object","properties":{} })),
        s("get_dialogs", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test], true, true, Some("get_dialogs"),
          "List JS dialogs (alert/confirm/prompt) the page fired since automation started. Dialogs are auto-dismissed (confirm=false, prompt=null) so automation never blocks — read this to check what the page was asking.",
          json!({ "type":"object","properties":{} })),
        // --- navigation / viewport ---
        s("go_back", Group::Tabs, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], true, false, Some("go_back"),
          "Navigate the tab back in history (like the browser's back button). Use after following a link into a dead end or when a form post should return to the previous page.",
          json!({ "type":"object","properties":{} })),
        s("go_forward", Group::Tabs, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], true, false, Some("go_forward"),
          "Navigate the tab forward in history (like the browser's forward button).",
          json!({ "type":"object","properties":{} })),
        s("set_zoom", Group::Tabs, Confirm::Scene,
          &[Scene::Generic, Scene::Agent], true, false, Some("set_zoom"),
          "Set the page zoom factor (1.0 = 100%, range 0.25–5.0; out-of-range values are clamped). Zooming out reveals more content; zooming in magnifies. Note it also changes innerWidth/innerHeight reported in get_state().",
          json!({ "type":"object","properties":{ "factor":{ "type":"number","description":"Zoom factor, e.g. 1.0, 1.25, 0.8." } },"required":["factor"] })),
        s("resize_viewport", Group::Tabs, Confirm::Scene,
          &[Scene::Generic, Scene::Agent], true, false, Some("resize_viewport"),
          "Emulate a viewport size for responsive/mobile testing: the page re-renders at width×height CSS px (letterboxed in the window), get_state() reports the emulated innerWidth/innerHeight, and screenshots capture exactly the emulated viewport. Pass width=0 to reset to the full window size.",
          json!({ "type":"object","properties":{
            "width":{ "type":"number","description":"Viewport width in CSS px (0 or omitted resets to full window)." },
            "height":{ "type":"number","description":"Viewport height in CSS px (0 or omitted resets to full window)." }
          },"required":["width","height"] })),
        // --- extra interactions ---
        s("double_click", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, Some("double_click"),
          "Double-click an element by its numeric id (select a word, open folders, activate media controls). Fires the full dblclick sequence plus native default actions (link navigation works); if nothing observable happens it automatically retries with REAL OS-level double clicks.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] } },"required":["element_id"] })),
        s("focus_element", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent, Scene::Test], false, false, Some("focus_element"),
          "Move keyboard focus to an element by its numeric id WITHOUT clicking it (reveal focus styles, prepare a field for typing, expand dropdowns on focus).",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] } },"required":["element_id"] })),
        // --- tab management ---
        s("list_tabs", Group::Tabs, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Crawler], true, true, Some("list_tabs"),
          "List the open browser tabs as `id | title | url` lines (one per tab). Use to find a tab's id before switch_tab/close_tab, or to check what a task's new tabs opened.",
          json!({ "type":"object","properties":{} })),
        s("switch_tab", Group::Tabs, Confirm::Custom,
          &[Scene::Generic, Scene::Agent, Scene::Crawler], true, false, Some("switch_tab"),
          "Switch to a different tab by its id (from list_tabs / get_page_state).",
          json!({ "type":"object","properties":{ "tab_id":{ "type":"string" } },"required":["tab_id"] })),
        s("new_tab", Group::Tabs, Confirm::Custom,
          &[Scene::Generic, Scene::Agent, Scene::Crawler], true, false, Some("new_tab"),
          "Open a new browser tab. Optionally navigate it to a URL (`file:` URLs — local files — always ask the user to confirm).",
          json!({ "type":"object","properties":{ "url":{ "type":"string" } } })),
        s("close_tab", Group::Tabs, Confirm::Custom,
          // NOT plan-readonly: closing a tab is a mutation of the user's
          // browser, and its own confirmation only asks when the target is not
          // one the agent opened — the tab the user handed it is in that set, so
          // plan mode used to let the model close it with no approval at all.
          &[Scene::Generic, Scene::Agent, Scene::Crawler], false, false, Some("close_tab"),
          "Close a browser tab by its id (from list_tabs). If the current tab is closed, the agent continues on the newly active tab.",
          json!({ "type":"object","properties":{ "tab_id":{ "type":"string","description":"Tab id; omit or empty to close the current tab." } } })),
        // --- escape hatch ---
        s("evaluate", Group::Interaction, Confirm::Scene,
          &[Scene::Generic, Scene::Agent], false, false, Some("evaluate"),
          "Execute JavaScript in the page and return the result as JSON (host-injected, so page CSP blocks neither it nor page APIs — use as an escape hatch when other tools can't accomplish the task, e.g. reading computed styles or calling page APIs). Pass a single expression, or statements with an explicit `return` to return a value; `var` does not persist between calls (use `window.x` for cross-call state).",
          json!({ "type":"object","properties":{ "expression":{ "type":"string","description":"A JavaScript expression returning a JSON-serializable value, or statements with an explicit `return`." } },"required":["expression"] })),
        // --- HTTP (curl mode) ---
        s("curl", Group::Net, Confirm::Custom,
          &[], false, false, None,
          "Send a raw HTTP request (like curl) and return the status, headers, and body. Bypasses page CORS. Optionally send the current page's cookies (use_cookies: true) to act as the logged-in session. Use for API testing, POST requests, and fetching data the page can't.",
          json!({ "type":"object","properties":{
            "method":{ "type":"string","enum":["GET","POST","PUT","DELETE","PATCH","HEAD"],"description":"HTTP method, default GET." },
            "url":{ "type":"string","description":"Full URL to request." },
            "headers":{ "type":"object","description":"Extra request headers (name -> value)." },
            "body":{ "type":"string","description":"Request body (for POST/PUT/PATCH), e.g. JSON or form text." },
            "use_cookies":{ "type":"boolean","description":"True to attach the current page's cookies (keeps the browser session)." }
          },"required":["url"] })),
        // --- front-end / back-end source analysis (enhanced mode) ---
        s("page_source", Group::Net, Confirm::Custom,
          &[], false, false, None,
          "Return the current page's FRONT-END source: url, title, the rendered HTML (truncated to 50k chars), and the URLs of its external scripts and stylesheets. Use this to analyze how the page is built — layout, forms, inline logic, and which API endpoints it talks to. Set `scripts: true` to ALSO fetch the contents of the page's external scripts/styles from the engine (first 6 resources, each truncated to 15k chars, whole fetch bounded to ~20s; total result capped at 90k chars) for analyzing inline anti-bot or API-key logic. Otherwise use evaluate() to read a specific external script's content.",
          json!({ "type":"object","properties":{
            "scripts":{ "type":"boolean","description":"Also fetch the contents of the page's external scripts/styles (truncated). Default false." }
          } })),
        s("list_files", Group::Files, Confirm::ReadOnly,
          &[], true, true, None,
          "List the files in the configured workspace directory (the project's BACK-END source): relative paths, recursively, with sizes. Use together with read_file to study the server code (routes, controllers, API handlers, configs) when analyzing a full-stack app. Reports 'workspace unavailable' when no workspace is configured.",
          json!({ "type":"object","properties":{
            "dir":{ "type":"string","description":"Optional subdirectory to list, relative to the workspace root." }
          } })),
        s("read_file", Group::Files, Confirm::ReadOnly,
          &[], true, true, None,
          "Read a text file from the configured workspace directory (the project's BACK-END source) by its relative path. Pass start_line/end_line (1-based, inclusive) to read just a range of a large file instead of the whole thing — `start_line` alone reads a 200-line window from that line; without either the content is truncated to 40k chars. Reports 'workspace unavailable' when no workspace is configured.",
          json!({ "type":"object","properties":{
            "path":{ "type":"string","description":"Relative path inside the workspace, e.g. 'server/main.py' or 'src/api/routes.ts'." },
            "start_line":{ "type":"number","description":"First line to read (1-based), when reading a range." },
            "end_line":{ "type":"number","description":"Last line to read (inclusive)." }
          },"required":["path"] })),
        s("search_files", Group::Files, Confirm::ReadOnly,
          &[], true, true, None,
          "Search the workspace source code (the project's BACK-END) for a keyword — case-insensitive text match, generated dirs (node_modules, dist, …) and binary files are skipped. Returns up to 60 matches as `path:line: text`. Use this INSTEAD of reading files one by one to LOCATE where an endpoint, function, or string is defined, then read_file() the exact region.",
          json!({ "type":"object","properties":{
            "query":{ "type":"string","description":"Keyword to find, e.g. a route path ('/api/login'), a function name, or a field." },
            "limit":{ "type":"number","description":"Max matches, default 60." }
          },"required":["query"] })),
        // --- human-like operation (real mouse/keyboard via native input) ---
        s("mouse_move", Group::Interaction, Confirm::Scene,
          &[], false, false, None,
          mouse_desc!("Move the REAL system mouse cursor to a page coordinate. The cursor visibly moves on screen."),
          json!({ "type":"object","properties":{
            "x":{ "type":"number","description":"Page x coordinate (CSS px) of the target point — the element list's `x`, not a screenshot vx/vy." },
            "y":{ "type":"number","description":"Page y coordinate (CSS px) of the target point — the element list's `y`, not a screenshot vx/vy." }
          },"required":["x","y"] })),
        s("mouse_click", Group::Interaction, Confirm::Scene,
          &[], false, false, None,
          mouse_desc!("Move the REAL system mouse to a page coordinate and click it (left button by default)."),
          json!({ "type":"object","properties":{
            "x":{ "type":"number","description":"Page x coordinate (CSS px) — the element list's `x`, not a screenshot vx/vy." },
            "y":{ "type":"number","description":"Page y coordinate (CSS px) — the element list's `y`, not a screenshot vx/vy." },
            "button":{ "type":"string","enum":["left","right","middle"],"description":"Default left." }
          },"required":["x","y"] })),
        s("mouse_wheel", Group::Interaction, Confirm::Scene,
          &[], false, false, None,
          mouse_desc!("Move the REAL system mouse to a page coordinate and scroll the wheel there. Positive dy scrolls up, negative scrolls down."),
          json!({ "type":"object","properties":{
            "x":{ "type":"number","description":"Page x coordinate (CSS px) — the element list's `x`, not a screenshot vx/vy." },
            "y":{ "type":"number","description":"Page y coordinate (CSS px) — the element list's `y`, not a screenshot vx/vy." },
            "dy":{ "type":"number","description":"Wheel delta in lines; e.g. -3 scrolls down 3 clicks." }
          },"required":["x","y","dy"] })),
        s("mouse_drag", Group::Interaction, Confirm::Scene,
          &[], false, false, None,
          mouse_desc!("Drag with the REAL system mouse: press the left button at (x1, y1), move through intermediate steps to (x2, y2), release. Use for sliders, drag-and-drop, and canvas drawing."),
          json!({ "type":"object","properties":{
            "x1":{ "type":"number","description":"Start page x coordinate (CSS px)." },
            "y1":{ "type":"number","description":"Start page y coordinate (CSS px)." },
            "x2":{ "type":"number","description":"End page x coordinate (CSS px)." },
            "y2":{ "type":"number","description":"End page y coordinate (CSS px)." },
            "steps":{ "type":"number","description":"Intermediate move steps (default 10, 2-50)." }
          },"required":["x1","y1","x2","y2"] })),
        s("key_press", Group::Interaction, Confirm::Scene,
          &[], false, false, Some("key_press"),
          "Press a key on the REAL keyboard (e.g. 'Enter', 'Escape', 'Tab', 'ArrowDown', 'a', '1'). Typed into whatever has real focus.",
          json!({ "type":"object","properties":{ "key":{ "type":"string","description":"Key name or single character." } },"required":["key"] })),
        s("type_text", Group::Interaction, Confirm::Scene,
          &[], false, false, Some("type_text"),
          "Type a string of text on the REAL keyboard (character by character, with Shift for capitals/punctuation). Lands wherever the real focus is.",
          json!({ "type":"object","properties":{ "text":{ "type":"string","description":"The text to type." } },"required":["text"] })),
        s("wait", Group::Observe, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test], true, true, Some("wait"),
          "Pause for a specified duration (milliseconds) to let animations, AJAX, or lazy-loaded content settle.",
          json!({ "type":"object","properties":{ "duration_ms":{ "type":"number","description":"ms to wait, default 1000" } } })),
        // --- task checklist ---
        s("todo_write", Group::Meta, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, false, None,
          "Maintain the task checklist for the current run. Call it BEFORE starting any multi-step task (2+ steps) with the complete plan, then again whenever a step starts or finishes. Always send the ENTIRE list — it REPLACES the previous one (no partial updates). Exactly ONE item may be in_progress at a time; mark items completed the moment they finish. Trivial single-step tasks can skip the checklist. The result echoes the canonical list with counts.",
          json!({
            "type":"object",
            "properties":{
              "items":{
                "type":"array",
                "items":{
                  "type":"object",
                  "properties":{
                    "content":{ "type":"string","description":"One concrete step of the task." },
                    "status":{ "type":"string","enum":["pending","in_progress","completed"],"description":"pending / in_progress / completed." }
                  },
                  "required":["content","status"]
                }
              }
            },
            "required":["items"]
          })),
        s("ask_user_question", Group::Meta, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, false, None,
          "Ask the user a question when you genuinely need input you cannot obtain from the page: a preference, a decision, a credential, or an ambiguous instruction. The tool PAUSES the run until the user answers (or up to 120s); the result carries their answers, one per question, in order. Prefer answering from the page yourself; ask only when the answer truly cannot be derived. Up to 5 questions per call; give each question a short header, and offer concrete options (put your recommended option FIRST and mark it with \"(Recommended)\") plus allow multi_select for pick-many questions.",
          json!({
            "type":"object",
            "properties":{
              "questions":{
                "type":"array",
                "maxItems":5,
                "items":{
                  "type":"object",
                  "properties":{
                    "question":{ "type":"string","description":"The complete question, specific and self-contained." },
                    "header":{ "type":"string","description":"Very short label (max ~12 chars) shown as a tag." },
                    "options":{
                      "type":"array",
                      "items":{
                        "type":"object",
                        "properties":{
                          "label":{ "type":"string","description":"Short display text (1-5 words)." },
                          "description":{ "type":"string","description":"Explanation of what choosing this option means." }
                        },
                        "required":["label"]
                      }
                    },
                    "multi_select":{ "type":"boolean","description":"Allow multiple answers (default false)." }
                  },
                  "required":["question"]
                }
              }
            },
            "required":["questions"]
          })),
        // --- plan mode (计划-执行分离): plan first, execute after approval ---
        s("enter_plan_mode", Group::Meta, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, false, None,
          "Switch this run into PLAN MODE: from now on you must write out a COMPLETE markdown plan of the whole task (starting with a `#` heading) BEFORE any action. While in plan mode, read-only tools (get_state, extract, read_file, screenshot, list_files, …) remain available for planning, but you must NOT mutate the page. When the plan is ready, submit it via exit_plan_mode for user approval — execution starts only after approval. Calling it again is a no-op.",
          json!({ "type":"object","properties":{} })),
        s("exit_plan_mode", Group::Meta, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, false, None,
          "Submit your plan for user approval and leave plan mode. `plan` must be the COMPLETE markdown plan of the whole remaining task, starting with a `#` heading. The user reviews it (Approve / Keep planning); approval exits plan mode and returns the approved plan — then follow it step by step. Rejection keeps you in plan mode: refine the plan and resubmit. If the user does not answer within 120s the plan is NOT approved: plan mode stays on and no further approval dialog is shown for this run — do NOT resubmit; call done with success=false and the plan in the summary, and wait for the user.",
          json!({ "type":"object","properties":{
              "plan":{ "type":"string","description":"The complete markdown plan, starting with a `#` heading." }
          },"required":["plan"] })),
        // --- goals: long-running objectives with automatic rounds ---
        s("get_goal", Group::Meta, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, false, None,
          "Return the current goal state (objective, phase, rounds started / max). Create one for long-running tasks so the run keeps going automatically.",
          json!({ "type":"object","properties":{} })),
        s("create_goal", Group::Meta, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, false, None,
          "Start a goal for this run (one per run; update_goal edits it): `objective` plus optional `max_rounds` (default 64). While the goal is ACTIVE, calling done() ends the ROUND instead of the run — the engine starts the next round automatically until the goal completes, is blocked, or the rounds run out. Use this for tasks that need many steps beyond a single turn.",
          json!({ "type":"object","properties":{
              "objective":{ "type":"string","description":"The overall objective to keep working toward." },
              "max_rounds":{ "type":"integer","description":"Optional round budget (default 64)." }
          },"required":["objective"] })),
        s("update_goal", Group::Meta, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, false, None,
          "Update the run's goal. `action` ∈ edit | pause | resume | complete | block | clear. edit replaces the objective; pause/resume toggle automatic rounds; complete marks success (then call done() to finish); block reports a hard blocker with `reason` — only after you have genuinely tried multiple strategies (3 consecutive failed rounds auto-block); clear removes the goal so done() ends the run as usual.",
          json!({ "type":"object","properties":{
              "action":{ "type":"string","enum":["edit","pause","resume","complete","block","clear"],"description":"What to do." },
              "objective":{ "type":"string","description":"New objective (edit only)." },
              "reason":{ "type":"string","description":"Blocker explanation (block only)." }
          },"required":["action"] })),
        // --- finish ---
        s("done", Group::Finish, Confirm::ReadOnly,
          &[Scene::Generic, Scene::Agent, Scene::Test, Scene::Security, Scene::Crawler, Scene::Analytics], true, false, None,
          "Report that the task is finished, with the final answer/summary/report. `success` declares whether the task was actually accomplished (default true); when it could not be completed, pass success=false and explain why in `error`. Never claim success for a result you did not verify.",
          json!({ "type":"object","properties":{
              "summary":{ "type":"string","description":"Final answer / summary / report for the user." },
              "success":{ "type":"boolean","description":"Whether the task was accomplished (default true)." },
              "error":{ "type":"string","description":"Why the task could not be completed, when success=false." }
          },"required":["summary"] })),
    ]
}

/// The whole catalog, in model-visible order.
pub(crate) fn all() -> &'static [ToolSpec] {
    &REGISTRY
}

/// One tool by name.
pub(crate) fn by_name(name: &str) -> Option<&'static ToolSpec> {
    REGISTRY.iter().find(|s| s.name == name)
}

/// The names a scene may use (catalog order).
pub(crate) fn scene_names(scene: Scene) -> Vec<&'static str> {
    REGISTRY
        .iter()
        .filter(|s| s.scenes.contains(&scene))
        .map(|s| s.name)
        .collect()
}

/// The names dispatched by one group module. (Test-facing: dispatch routes
/// via `group_of`; the snapshots below lock group membership.)
#[cfg(test)]
pub(crate) fn group_names(group: Group) -> Vec<&'static str> {
    REGISTRY
        .iter()
        .filter(|s| s.group == group)
        .map(|s| s.name)
        .collect()
}

/// Which group dispatches this tool (`None` for unknown / loop-intercepted).
pub(crate) fn group_of(name: &str) -> Option<Group> {
    by_name(name).map(|s| s.group)
}

/// Confirmation policy. External MCP tools (`mcp_<server>_<hash>_<tool>_<hash>`)
/// are gated like the other `Custom` tools — they are unknown code with unknown
/// side effects (send mail, delete a file…), so a blanket 手动/白名单 policy must
/// reach them too; the dispatch's MCP branch runs the dialog. Unknown names
/// that are neither cataloged nor MCP (chat's intercepted `update_plan`, a
/// typo the whitelist check refuses first) stay read-only.
pub(crate) fn confirm_of(name: &str) -> Confirm {
    match by_name(name) {
        Some(s) => s.confirm,
        None if name.starts_with(crate::agent::mcp_client::MCP_TOOL_PREFIX) => Confirm::Custom,
        None => Confirm::ReadOnly,
    }
}

/// Whether the tool may run in plan mode. Allowlist semantics: anything
/// unlisted — including future tools and `mcp_*` calls — is NOT read-only.
pub(crate) fn is_plan_readonly(name: &str) -> bool {
    by_name(name).is_some_and(|s| s.plan_readonly)
}

/// Whether the tool may join a concurrent read-only batch.
pub(crate) fn is_parallel_safe(name: &str) -> bool {
    by_name(name).is_some_and(|s| s.parallel_safe)
}

/// The chat modes' shared base: every Agent-scene tool except the meta
/// bookkeeping group (each chat engine supplies its own meta variants — the
/// checklist panel's `update_plan`, plain-text replies). Deriving from the
/// registry keeps the modes and the Agent scene from drifting apart; before
/// the registry this was the hand-maintained `FULL_INTERACTIVE_TOOLS` const
/// concatenated at compile time.
pub(crate) fn full_interactive_names() -> Vec<&'static str> {
    REGISTRY
        .iter()
        .filter(|s| s.scenes.contains(&Scene::Agent) && s.group != Group::Meta)
        .map(|s| s.name)
        .collect()
}

/// MCP-only tools with no agent-catalog counterpart (they drive browser
/// plumbing directly rather than mirroring an agent tool).
pub(crate) const MCP_ONLY_TOOLS: &[&str] = &[
    "run_agent_task",
    "set_automation",
    "set_dialog_response",
    "find_in_page",
    "load_skill",
];

/// Whether the MCP tool with this name mutates page/browser state and so
/// participates in the MCP execution-mode gate (手动 / 白名单 modes ask before
/// running mutating tools). Derived from the counterpart agent tool's
/// confirmation policy — Scene/Custom tools mutate, ReadOnly ones don't —
/// so a registry edit updates this classification automatically.
pub(crate) fn mcp_is_mutating(name: &str) -> bool {
    if let Some(spec) = REGISTRY.iter().find(|s| s.mcp == Some(name)) {
        return !matches!(spec.confirm, Confirm::ReadOnly);
    }
    // MCP-only tools: `run_agent_task` delegates the whole agent (it can do
    // anything) and `set_dialog_response` answers a page dialog — both
    // mutate. `find_in_page` / `load_skill` are reads; `set_automation` only
    // toggles observability capture.
    matches!(name, "run_agent_task" | "set_dialog_response")
}

/// The external MCP tool surface: every catalog tool that declares an MCP
/// counterpart (catalog order), then the MCP-only extras. The router test in
/// `mcp/tools.rs` locks this against the actually-registered `#[tool]` routes.
pub(crate) fn mcp_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = REGISTRY.iter().filter_map(|s| s.mcp).collect();
    names.extend_from_slice(MCP_ONLY_TOOLS);
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: Vec<&'static str>) -> std::collections::HashSet<&'static str> {
        v.into_iter().collect()
    }

    /// The catalog is exactly this, in this order (order = model-visible).
    #[test]
    fn catalog_snapshot() {
        let names: Vec<&str> = REGISTRY.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec![
                "click",
                "fill",
                "select_option",
                "press_key",
                "type",
                "scroll",
                "scroll_element",
                "navigate",
                "extract",
                "extract_all",
                "extract_table",
                "extract_links",
                "get_state",
                "find_element",
                "zoom_region",
                "dismiss_overlay",
                "search",
                "fill_secret",
                "set_humanize",
                "get_request_detail",
                "get_cookies",
                "clear_site_data",
                "download",
                "list_downloads",
                "remember_site",
                "save_procedure",
                "list_procedures",
                "read_procedure",
                "wait_for_selector",
                "wait_for_load",
                "wait_for_url",
                "wait_for_text",
                "wait_for_network_idle",
                "locate_element",
                "assert",
                "check",
                "screenshot",
                "hover",
                "upload_file",
                "drag",
                "get_attrs",
                "extract_structured",
                "get_console_messages",
                "get_network_requests",
                "get_aria_snapshot",
                "check_accessibility",
                "get_dialogs",
                "go_back",
                "go_forward",
                "set_zoom",
                "resize_viewport",
                "double_click",
                "focus_element",
                "list_tabs",
                "switch_tab",
                "new_tab",
                "close_tab",
                "evaluate",
                "curl",
                "page_source",
                "list_files",
                "read_file",
                "search_files",
                "mouse_move",
                "mouse_click",
                "mouse_wheel",
                "mouse_drag",
                "key_press",
                "type_text",
                "wait",
                "todo_write",
                "ask_user_question",
                "enter_plan_mode",
                "exit_plan_mode",
                "get_goal",
                "create_goal",
                "update_goal",
                "done",
            ]
        );
        // Uniqueness is implied by the exact vec above, but cheap to restate.
        let mut seen = std::collections::HashSet::new();
        for s in &*REGISTRY {
            assert!(seen.insert(s.name), "duplicate tool `{}`", s.name);
        }
    }

    /// The scene whitelists, snapshotted from the pre-registry hand-written
    /// lists — a wrong flag while porting (or a future edit) fails here
    /// instead of silently changing what a scene may call.
    #[test]
    fn scene_snapshots() {
        assert_eq!(
            set(scene_names(Scene::Generic)),
            set(vec![
                "click",
                "fill",
                "type",
                "scroll",
                "navigate",
                "extract",
                "extract_all",
                "extract_table",
                "hover",
                "wait_for_load",
                "wait_for_selector",
                "wait_for_url",
                "wait_for_text",
                "wait_for_network_idle",
                "screenshot",
                "switch_tab",
                "new_tab",
                "close_tab",
                "list_tabs",
                "evaluate",
                "check",
                "wait",
                "upload_file",
                "scroll_element",
                "select_option",
                "press_key",
                "get_attrs",
                "get_state",
                "locate_element",
                "get_console_messages",
                "get_network_requests",
                "get_aria_snapshot",
                "check_accessibility",
                "get_dialogs",
                "go_back",
                "go_forward",
                "set_zoom",
                "resize_viewport",
                "double_click",
                "focus_element",
                "find_element",
                "dismiss_overlay",
                "zoom_region",
                "search",
                "fill_secret",
                "set_humanize",
                "get_request_detail",
                "get_cookies",
                "clear_site_data",
                "download",
                "list_downloads",
                "remember_site",
                "save_procedure",
                "list_procedures",
                "read_procedure",
                "todo_write",
                "ask_user_question",
                "enter_plan_mode",
                "exit_plan_mode",
                "get_goal",
                "create_goal",
                "update_goal",
                "done",
            ])
        );
        assert_eq!(
            set(scene_names(Scene::Agent)),
            set(vec![
                "click",
                "double_click",
                "fill",
                "type",
                "select_option",
                "press_key",
                "scroll",
                "scroll_element",
                "hover",
                "drag",
                "focus_element",
                "upload_file",
                "navigate",
                "go_back",
                "go_forward",
                "extract",
                "extract_all",
                "extract_table",
                "extract_links",
                "extract_structured",
                "get_state",
                "locate_element",
                "find_element",
                "zoom_region",
                "search",
                "dismiss_overlay",
                "get_attrs",
                "wait",
                "wait_for_load",
                "wait_for_selector",
                "wait_for_url",
                "wait_for_text",
                "wait_for_network_idle",
                "screenshot",
                "get_console_messages",
                "get_network_requests",
                "get_request_detail",
                "get_aria_snapshot",
                "check_accessibility",
                "get_dialogs",
                "switch_tab",
                "new_tab",
                "close_tab",
                "list_tabs",
                "set_zoom",
                "resize_viewport",
                "evaluate",
                "check",
                "get_cookies",
                "clear_site_data",
                "download",
                "list_downloads",
                "remember_site",
                "list_procedures",
                "read_procedure",
                "fill_secret",
                "set_humanize",
                "done",
                "todo_write",
                "ask_user_question",
                "enter_plan_mode",
                "exit_plan_mode",
                "get_goal",
                "create_goal",
                "update_goal",
            ])
        );
        assert_eq!(
            set(scene_names(Scene::Test)),
            set(vec![
                "click",
                "fill",
                "type",
                "select_option",
                "press_key",
                "scroll",
                "scroll_element",
                "navigate",
                "wait_for_selector",
                "wait_for_load",
                "wait_for_url",
                "wait_for_text",
                "wait_for_network_idle",
                "wait",
                "get_state",
                "locate_element",
                "extract",
                "extract_all",
                "extract_table",
                "extract_links",
                "check",
                "assert",
                "screenshot",
                "list_tabs",
                "todo_write",
                "ask_user_question",
                "enter_plan_mode",
                "exit_plan_mode",
                "get_goal",
                "create_goal",
                "update_goal",
                "done",
                "get_console_messages",
                "get_network_requests",
                "get_aria_snapshot",
                "check_accessibility",
                "get_dialogs",
                "go_back",
                "go_forward",
                "double_click",
                "focus_element",
                "find_element",
                "dismiss_overlay",
                "zoom_region",
                "search",
                "get_request_detail",
                "remember_site",
                "list_procedures",
                "read_procedure",
            ])
        );
        assert_eq!(
            set(scene_names(Scene::Security)),
            set(vec![
                "extract",
                "extract_links",
                "extract_all",
                "scroll",
                "wait_for_load",
                "wait_for_text",
                "wait_for_network_idle",
                "get_state",
                "locate_element",
                "screenshot",
                "todo_write",
                "ask_user_question",
                "enter_plan_mode",
                "exit_plan_mode",
                "get_goal",
                "create_goal",
                "update_goal",
                "done",
                "get_console_messages",
                "get_network_requests",
                "get_aria_snapshot",
                "check_accessibility",
            ])
        );
        assert_eq!(
            set(scene_names(Scene::Crawler)),
            set(vec![
                "extract_all",
                "extract_table",
                "extract_links",
                "extract_structured",
                "get_state",
                "screenshot",
                "scroll",
                "navigate",
                "wait_for_selector",
                "wait_for_load",
                "wait_for_url",
                "wait_for_text",
                "wait_for_network_idle",
                "new_tab",
                "switch_tab",
                "close_tab",
                "list_tabs",
                "find_element",
                "zoom_region",
                "todo_write",
                "ask_user_question",
                "enter_plan_mode",
                "exit_plan_mode",
                "get_goal",
                "create_goal",
                "update_goal",
                "done",
            ])
        );
        assert_eq!(
            set(scene_names(Scene::Analytics)),
            set(vec![
                "extract_table",
                "extract_all",
                "extract",
                "extract_structured",
                "get_state",
                "navigate",
                "wait_for_load",
                "wait_for_text",
                "wait_for_network_idle",
                "scroll",
                "screenshot",
                "todo_write",
                "ask_user_question",
                "enter_plan_mode",
                "exit_plan_mode",
                "get_goal",
                "create_goal",
                "update_goal",
                "done",
            ])
        );
    }

    /// The chat modes' base (pre-registry `FULL_INTERACTIVE_TOOLS`): Agent
    /// scene minus the meta group, and exactly the old hand-written list.
    #[test]
    fn full_interactive_snapshot() {
        let names = full_interactive_names();
        assert_eq!(
            set(names.clone()),
            set(vec![
                "click",
                "double_click",
                "fill",
                "type",
                "select_option",
                "press_key",
                "scroll",
                "scroll_element",
                "hover",
                "drag",
                "focus_element",
                "upload_file",
                "navigate",
                "go_back",
                "go_forward",
                "extract",
                "extract_all",
                "extract_table",
                "extract_links",
                "extract_structured",
                "get_state",
                "locate_element",
                "find_element",
                "zoom_region",
                "search",
                "dismiss_overlay",
                "get_attrs",
                "wait",
                "wait_for_load",
                "wait_for_selector",
                "wait_for_url",
                "wait_for_text",
                "wait_for_network_idle",
                "screenshot",
                "get_console_messages",
                "get_network_requests",
                "get_request_detail",
                "get_aria_snapshot",
                "check_accessibility",
                "get_dialogs",
                "switch_tab",
                "new_tab",
                "close_tab",
                "list_tabs",
                "set_zoom",
                "resize_viewport",
                "evaluate",
                "check",
                "get_cookies",
                "clear_site_data",
                "download",
                "list_downloads",
                "remember_site",
                "list_procedures",
                "read_procedure",
                "fill_secret",
                "set_humanize",
                "done",
            ])
        );
        // Derived as: Agent scene minus meta — by construction, restated.
        for name in &names {
            let spec = by_name(name).expect("derived names come from the registry");
            assert!(spec.scenes.contains(&Scene::Agent));
            assert_ne!(spec.group, Group::Meta);
        }
    }

    /// The dispatch-group membership, snapshotted from the pre-registry
    /// group consts. Every dispatched tool lands in exactly one group by
    /// construction; the snapshot locks WHICH group.
    #[test]
    fn group_snapshots() {
        assert_eq!(
            set(group_names(Group::Interaction)),
            set(vec![
                "click",
                "fill",
                "type",
                "scroll",
                "scroll_element",
                "select_option",
                "press_key",
                "hover",
                "double_click",
                "focus_element",
                "drag",
                "upload_file",
                "fill_secret",
                "set_humanize",
                "search",
                "dismiss_overlay",
                "evaluate",
                "mouse_move",
                "mouse_click",
                "mouse_wheel",
                "mouse_drag",
                "key_press",
                "type_text",
            ])
        );
        assert_eq!(
            set(group_names(Group::Observe)),
            set(vec![
                "extract",
                "extract_all",
                "extract_table",
                "extract_links",
                "extract_structured",
                "get_state",
                "wait_for_selector",
                "wait_for_load",
                "wait_for_url",
                "locate_element",
                "wait_for_text",
                "wait_for_network_idle",
                "assert",
                "check",
                "screenshot",
                "find_element",
                "zoom_region",
                "get_attrs",
                "get_console_messages",
                "get_network_requests",
                "get_aria_snapshot",
                "check_accessibility",
                "get_dialogs",
                "get_request_detail",
                "get_cookies",
                "wait",
            ])
        );
        assert_eq!(
            set(group_names(Group::Tabs)),
            set(vec![
                "navigate",
                "go_back",
                "go_forward",
                "set_zoom",
                "resize_viewport",
                "switch_tab",
                "new_tab",
                "close_tab",
                "list_tabs",
            ])
        );
        assert_eq!(
            set(group_names(Group::Net)),
            set(vec![
                "download",
                "list_downloads",
                "curl",
                "page_source",
                "clear_site_data"
            ])
        );
        assert_eq!(
            set(group_names(Group::Files)),
            set(vec![
                "list_files",
                "read_file",
                "search_files",
                "remember_site",
                "save_procedure",
                "list_procedures",
                "read_procedure",
            ])
        );
        assert_eq!(
            set(group_names(Group::Meta)),
            set(vec![
                "todo_write",
                "ask_user_question",
                "enter_plan_mode",
                "exit_plan_mode",
                "get_goal",
                "create_goal",
                "update_goal",
            ])
        );
        assert_eq!(set(group_names(Group::Finish)), set(vec!["done"]));
    }

    /// Structural policy invariants (the rules the old comments asked future
    /// tools to follow — now enforced):
    /// 1. every INTERACTIVE tool must be Scene- or Custom-gated, never the
    ///    read-only default;
    /// 2. parallel-safe tools are dispatched (a Finish/unknown tool can't
    ///    join a batch);
    /// 3. MCP counterparts are unique and never collide with agent names.
    #[test]
    fn policy_invariants() {
        for s in &*REGISTRY {
            if s.group == Group::Interaction {
                assert_ne!(
                    s.confirm,
                    Confirm::ReadOnly,
                    "interactive tool `{}` must be Scene- or Custom-gated",
                    s.name
                );
            }
            if s.parallel_safe {
                assert!(
                    matches!(
                        s.group,
                        Group::Observe | Group::Files | Group::Tabs | Group::Net
                    ),
                    "parallel-safe tool `{}` is not a dispatched read",
                    s.name
                );
            }
        }
        let mut mcp_seen = std::collections::HashSet::new();
        for s in &*REGISTRY {
            if let Some(m) = s.mcp {
                assert!(mcp_seen.insert(m), "MCP name `{m}` mapped by two tools");
            }
        }
    }

    /// Site memory / procedure stores are persistent cross-session writes:
    /// `Confirm::Scene` so Manual/Whitelist/Test blanket confirmation covers
    /// them, never plan-readonly. Pure procedure reads stay ungated and are
    /// plan-readonly (M10).
    #[test]
    fn site_memory_and_procedure_store_policies() {
        for write in ["remember_site", "save_procedure"] {
            let spec = by_name(write).unwrap();
            assert_eq!(spec.confirm, Confirm::Scene, "{write} must be Scene-gated");
            assert!(!spec.plan_readonly, "{write} mutates persistent storage");
        }
        for read in ["list_procedures", "read_procedure"] {
            let spec = by_name(read).unwrap();
            assert_eq!(spec.confirm, Confirm::ReadOnly, "{read} is a pure read");
            assert!(spec.plan_readonly, "{read} must be allowed in plan mode");
            assert!(spec.parallel_safe, "{read} stays parallel-safe");
        }
    }

    /// The MCP surface snapshot: 47 counterparts + 5 MCP-only = 52 names.
    #[test]
    fn mcp_surface_snapshot() {
        let names = mcp_names();
        assert_eq!(names.len(), 52);
        assert_eq!(
            set(names),
            set(vec![
                "navigate",
                "get_page_state",
                "click_element",
                "fill_element",
                "scroll",
                "extract_text",
                "extract_table",
                "find_in_page",
                "extract_links",
                "wait_for_selector",
                "wait_for_text",
                "wait_for_network_idle",
                "locate_element",
                "select_option",
                "press_key",
                "hover_element",
                "screenshot",
                "list_tabs",
                "run_agent_task",
                "new_tab",
                "switch_tab",
                "close_tab",
                "evaluate",
                "extract_all",
                "extract_structured",
                "wait_for_load",
                "wait",
                "get_console_messages",
                "get_network_requests",
                "get_aria_snapshot",
                "check_accessibility",
                "get_dialogs",
                "set_dialog_response",
                "go_back",
                "go_forward",
                "set_zoom",
                "resize_viewport",
                "double_click",
                "focus_element",
                "type_text",
                "key_press",
                "set_automation",
                "find_element",
                "dismiss_overlay",
                "zoom_region",
                "get_request_detail",
                "search_page",
                "clear_site_data",
                "download",
                "list_downloads",
                "upload_file",
                "load_skill",
            ])
        );
    }

    /// The MCP execution-mode gate classification, snapshotted: mutating =
    /// every counterpart whose agent policy is Scene/Custom, plus
    /// run_agent_task / set_dialog_response. Reads and observability plumbing
    /// stay free in every mode.
    #[test]
    fn mcp_mutating_classification() {
        for name in [
            "navigate",
            "click_element",
            "fill_element",
            "scroll",
            "select_option",
            "press_key",
            "hover_element",
            "new_tab",
            "switch_tab",
            "close_tab",
            "evaluate",
            "dismiss_overlay",
            "search_page",
            "go_back",
            "go_forward",
            "set_zoom",
            "resize_viewport",
            "double_click",
            "focus_element",
            "type_text",
            "key_press",
            "clear_site_data",
            "run_agent_task",
            "set_dialog_response",
            "download",
            "upload_file",
        ] {
            assert!(mcp_is_mutating(name), "`{name}` must be MCP-mutating");
        }
        for name in [
            "get_page_state",
            "extract_text",
            "extract_all",
            "extract_structured",
            "extract_table",
            "extract_links",
            "wait",
            "wait_for_load",
            "wait_for_selector",
            "wait_for_text",
            "wait_for_network_idle",
            "locate_element",
            "find_element",
            "zoom_region",
            "get_request_detail",
            "screenshot",
            "list_tabs",
            "find_in_page",
            "get_console_messages",
            "get_network_requests",
            "get_aria_snapshot",
            "check_accessibility",
            "get_dialogs",
            "set_automation",
            "list_downloads",
            "load_skill",
        ] {
            assert!(!mcp_is_mutating(name), "`{name}` must be MCP-read-only");
        }
        // Consistency with the registry: the classification is DERIVED from
        // the counterpart's confirm policy — restate the derivation so a
        // future policy edit that should change it gets noticed here.
        for spec in &*REGISTRY {
            if let Some(mcp_name) = spec.mcp {
                assert_eq!(
                    mcp_is_mutating(mcp_name),
                    !matches!(spec.confirm, Confirm::ReadOnly),
                    "`{mcp_name}` classification drifted from `{}` policy",
                    spec.name
                );
            }
        }
    }

    /// A description is the model's only contract with a handler it cannot
    /// see. Each line pins a statement some handler relies on — a limit, a
    /// default, a gate, a coordinate space — so the two cannot drift apart
    /// again (page_source used to advertise 60k against a 50k cut, `check`
    /// said nothing about running JS with the page's privileges, the mouse
    /// tools pointed at screenshot coordinates the engine rejects).
    #[test]
    fn descriptions_state_what_the_handlers_enforce() {
        let desc = |tool: &str| -> &'static str { by_name(tool).unwrap().desc };
        let param = |tool: &str, param: &str| -> &'static str {
            by_name(tool).unwrap().params["properties"][param]["description"]
                .as_str()
                .unwrap_or_else(|| panic!("`{tool}.{param}` has no description"))
        };

        // `check` runs arbitrary JS with the page's full privileges, so it is
        // gated and kept out of plan mode like `evaluate`.
        let check = desc("check");
        assert!(check.contains("exactly like evaluate()"), "{check}");
        assert!(check.contains("it is confirmed"), "{check}");
        assert!(check.contains("BLOCKED in plan mode"), "{check}");

        // Real-mouse tools take PAGE coordinates, never screenshot ones.
        for tool in ["mouse_move", "mouse_click", "mouse_wheel", "mouse_drag"] {
            let d = desc(tool);
            assert!(d.contains("Coordinates are PAGE coordinates"), "{d}");
            assert!(
                d.contains("Do NOT use the screenshot's viewport `vx`/`vy`"),
                "{d}"
            );
            assert!(!d.contains("element list / screenshot"), "{d}");
        }

        // Limits and defaults the handlers really apply.
        let zoom = desc("set_zoom");
        assert!(zoom.contains("range 0.25–5.0"), "{zoom}");
        let scan = param("find_element", "timeout");
        let max_scan = crate::agent::tools::observe::FIND_ELEMENT_MAX_TIMEOUT_MS;
        assert!(
            scan.contains(&format!("default 10000 (max {max_scan})")),
            "{scan}"
        );
        // Pin the bridge clamp to the same shared constant instead of asserting
        // a hand-copied string while the JS silently caps at another number.
        let bridge = include_str!("../../injection/agent_bridge.js");
        let find_fn = bridge
            .split_once("function findElement(")
            .and_then(|(_, rest)| rest.get(..2500))
            .expect("bridge findElement implementation");
        assert!(
            find_fn.contains(&max_scan.to_string()),
            "bridge findElement timeout clamp must match {max_scan}"
        );
        let source = desc("page_source");
        assert!(source.contains("truncated to 50k chars"), "{source}");
        assert!(source.contains("bounded to ~20s"), "{source}");
        assert!(!source.contains("60k"), "{source}");
        let read = desc("read_file");
        assert!(read.contains("200-line window"), "{read}");
        let downloads = desc("list_downloads");
        assert!(downloads.contains("most recent first"), "{downloads}");

        // Gates the handlers enforce on their own, outside the scene policy.
        for tool in ["navigate", "new_tab"] {
            assert!(desc(tool).contains("file:"), "{tool}: {}", desc(tool));
        }
        let wipe = desc("clear_site_data");
        assert!(wipe.contains("ALWAYS asks the user to confirm"), "{wipe}");
        let remember = desc("remember_site");
        assert!(remember.contains("NEVER store secrets"), "{remember}");
        assert!(desc("assert").contains("UNVERIFIED"), "{}", desc("assert"));
        let close = param("close_tab", "tab_id");
        assert!(
            close.contains("omit or empty to close the current tab"),
            "{close}"
        );
    }
}
