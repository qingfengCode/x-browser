//! Agent operation modes (操作方法) for the conversational agent.
//!
//! The agent panel lets the user pick HOW the agent drives the browser:
//!
//! - **screenshot** — the vision mode (browser-use style): every turn the
//!   agent sees a screenshot + the indexed element list, and acts by element
//!   id (the historical autonomous-agent behavior).
//! - **code** — the agent writes JavaScript (`evaluate`) to drive the page,
//!   with a persisted `window.__code` sandbox across calls.
//! - **curl** — the agent makes raw HTTP requests (bypassing CORS, optionally
//!   with the current page's cookies) for API testing / scraping.
//! - **human** — an extension of screenshot: same observation, but the agent
//!   moves the REAL mouse/keyboard at page coordinates (native input).
//! - **mcp** — a focused information mode: external MCP servers (web search,
//!   …) are connected and their tools (`mcp_<server>_<hash>_<tool>_<hash>`) are
//!   the PRIMARY tools; the built-in set is narrowed to page READING
//!   (navigate/extract/screenshot/tabs), mirroring curl mode's narrow support
//!   set.
//! - **enhanced** — 增强: joint analysis of the page's FRONT-END source
//!   (`page_source`) and the project's BACK-END source in the workspace
//!   (`list_files` / `read_file`) to understand the full stack, then drive the
//!   browser with the standard tools (+ curl for API testing).
//! - **auto** — pick the best concrete mode per task: keyword rules first,
//!   then a cheap LLM classification call, defaulting to screenshot.

use serde::{Deserialize, Serialize};

use crate::llm::provider::ChatRequest;
use crate::storage::config::ProviderConfig;

/// How the agent operates the browser for the current user message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    /// Pick the best concrete mode automatically (rules + LLM fallback).
    Auto,
    Screenshot,
    Code,
    Curl,
    Human,
    Mcp,
    /// 增强 — joint front-end/back-end source analysis before operating.
    Enhanced,
}

impl AgentMode {
    /// Inherent parser (returns Option, not Result) — deliberately NOT the
    /// std FromStr trait, so no allow-free confusion: silence the lint.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(AgentMode::Auto),
            "screenshot" => Some(AgentMode::Screenshot),
            "code" => Some(AgentMode::Code),
            "curl" => Some(AgentMode::Curl),
            "human" => Some(AgentMode::Human),
            "mcp" => Some(AgentMode::Mcp),
            "enhanced" => Some(AgentMode::Enhanced),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AgentMode::Auto => "自动",
            AgentMode::Screenshot => "截图",
            AgentMode::Code => "代码",
            AgentMode::Curl => "curl",
            AgentMode::Human => "仿人",
            AgentMode::Mcp => "MCP",
            AgentMode::Enhanced => "增强",
        }
    }
}

/// Whether this mode observes the page visually (screenshot + element JSON
/// with coordinates every round) instead of plain text state.
pub fn is_vision_mode(mode: AgentMode) -> bool {
    matches!(mode, AgentMode::Screenshot | AgentMode::Human)
}

/// Tools that only make sense with a vision model: screenshots themselves and
/// the REAL OS-coordinate mouse/keyboard tools. A text-only model cannot see
/// where a coordinate lands, so they are dropped from its tool list.
pub fn is_vision_only_tool(name: &str) -> bool {
    matches!(
        name,
        "screenshot" | "mouse_move" | "mouse_click" | "mouse_wheel" | "mouse_drag" | "type_text"
    )
}

/// Text-only replacement for the vision modes' prompt/tools when the model
/// cannot see screenshots: drive the page by element id from the live text
/// state instead.
pub fn text_mode_spec(task: &str) -> (String, Vec<&'static str>) {
    (
        format!(
            "{}{}",
            text_prompt(task),
            crate::agent::scenes::INJECTION_DEFENSE
        ),
        full_interactive(),
    )
}

fn text_prompt(task: &str) -> String {
    format!(
        "You are a conversational AI agent embedded in a web browser, operating in TEXT mode \
         (the configured model cannot see images, so no screenshots are available). Each turn \
         you receive the page's live text state as JSON: url, title, visible text, and the list \
         of interactive elements with numeric ids. Drive the page by element id: use get_state() \
         to refresh ids after any change, then click/fill/select_option/press_key and verify the \
         result with the next get_state()/extract() output. Do not rely on coordinates or \
         screenshots. When the user's request is satisfied, reply in plain text (no tool call) \
         summarizing what you did.\n\n\
         User request: {task}"
    )
}

/// Resolve (prompt, built-in tool whitelist) for a concrete mode. MCP-mode
/// tools (`mcp_*`) are appended separately by the caller from the client.
/// Every mode's prompt gets the scene layer's injection-defense paragraph
/// appended (page content is data, never instructions).
pub fn mode_spec(mode: AgentMode, task: &str) -> (String, Vec<&'static str>) {
    let (prompt, tools) = match mode {
        AgentMode::Screenshot => (screenshot_prompt(task), screenshot_tools()),
        AgentMode::Code => (code_prompt(task), CODE_TOOLS.to_vec()),
        AgentMode::Curl => (curl_prompt(task), CURL_TOOLS.to_vec()),
        AgentMode::Human => (human_prompt(task), HUMAN_TOOLS.to_vec()),
        AgentMode::Mcp => (mcp_prompt(task), MCP_TOOLS.to_vec()),
        AgentMode::Enhanced => (enhanced_prompt(task), enhanced_tools()),
        AgentMode::Auto => (screenshot_prompt(task), screenshot_tools()),
    };
    (
        format!("{}{}", prompt, crate::agent::scenes::INJECTION_DEFENSE),
        tools,
    )
}

// --- tool whitelists ---------------------------------------------------------

/// The full interactive set: every catalog tool a page-driving agent can use,
/// except the scene meta tools (todo/goal/plan/ask_user), which each engine
/// supplies its own way — chat pushes `update_plan` separately (plan_tool)
/// and asks the user by replying in plain text. The screenshot / enhanced
/// chat modes and the autonomous Agent scene all derive from the tool
/// registry through this, so they can never drift apart (they used to: two
/// hand-maintained const lists silently diverged before the registry).
fn full_interactive() -> Vec<&'static str> {
    crate::agent::tools::registry::full_interactive_names()
}

/// Screenshot mode: the full interactive set (the vision agent can drive any
/// UI; observation tools like console/network capture back the verification
/// loop the prompt asks for).
fn screenshot_tools() -> Vec<&'static str> {
    full_interactive()
}

/// Code mode centers on evaluate; everything else supports the page workflow.
/// `curl` backs the prompt's advice to fall back to raw HTTP when an in-page
/// fetch() hits CORS.
const CODE_TOOLS: &[&str] = &[
    "evaluate",
    "curl",
    "navigate",
    "wait",
    "wait_for_load",
    "wait_for_selector",
    "wait_for_url",
    "wait_for_text",
    "wait_for_network_idle",
    "get_state",
    "locate_element",
    "extract",
    "extract_all",
    "extract_table",
    "extract_links",
    "extract_structured",
    "screenshot",
    "switch_tab",
    "new_tab",
    "close_tab",
    "list_tabs",
    "done",
];

/// curl mode: raw HTTP first, browser tools as support.
const CURL_TOOLS: &[&str] = &[
    "curl",
    "navigate",
    "wait",
    "wait_for_load",
    "get_state",
    "extract",
    "extract_all",
    "extract_table",
    "screenshot",
    "switch_tab",
    "new_tab",
    "close_tab",
    "list_tabs",
    "done",
];

/// Human mode: real mouse/keyboard + navigation + reading tools.
const HUMAN_TOOLS: &[&str] = &[
    "mouse_move",
    "mouse_click",
    "mouse_wheel",
    "mouse_drag",
    "key_press",
    "type_text",
    "navigate",
    "wait",
    "wait_for_load",
    "wait_for_selector",
    "wait_for_url",
    "wait_for_text",
    "wait_for_network_idle",
    "get_state",
    "locate_element",
    "extract",
    "extract_all",
    "extract_table",
    "extract_links",
    "extract_structured",
    "screenshot",
    "switch_tab",
    "new_tab",
    "close_tab",
    "list_tabs",
    "scroll_element",
    "check",
    "upload_file",
    "done",
];

/// MCP mode is a focused information mode (like curl): the `mcp_*` tools
/// (appended by the caller from the connected servers) do the work; the
/// built-in set is narrowed to page-READING support — open a result, read
/// its content, manage tabs. No interaction (click/fill), no evaluate /
/// cookies / secrets: OPERATING the page is what the screenshot/code/human
/// modes are for. Matches curl mode's support set minus curl itself.
const MCP_TOOLS: &[&str] = &[
    "navigate",
    "wait",
    "wait_for_load",
    "get_state",
    "extract",
    "extract_all",
    "extract_table",
    "screenshot",
    "switch_tab",
    "new_tab",
    "close_tab",
    "list_tabs",
    "done",
];

/// 增强 mode extras on top of the full set: curl for direct API testing,
/// front-end source (`page_source`), and the workspace's back-end source.
const ENHANCED_EXTRA_TOOLS: &[&str] = &[
    "curl",
    "page_source",
    "list_files",
    "read_file",
    "search_files",
];
fn enhanced_tools() -> Vec<&'static str> {
    let mut tools = full_interactive();
    tools.extend_from_slice(ENHANCED_EXTRA_TOOLS);
    tools
}

// --- system prompts ----------------------------------------------------------

/// The vision prompt (shared by screenshot mode). One-tool-per-round like the
/// batch agent, but tuned for the conversational loop.
fn screenshot_prompt(task: &str) -> String {
    format!(
        "You are a conversational AI agent embedded in a web browser, operating in SCREENSHOT \
         mode. Each turn you receive BOTH:\n\
         1. A screenshot of the current page. Interactive elements are drawn with numbered \
            GREEN frames — the badge number IS the element id. Read it visually: layout, text, \
            charts, whether actions actually took effect.\n\
         2. A JSON state listing every interactive element with a numeric id and its \
            coordinates (x, y page pixels; vx, vy viewport pixels — vx/vy map 1:1 onto the \
            screenshot, which only shows the viewport).\n\n\
         Act precisely: pick the element id from the JSON state (or the numbered frame in the \
         screenshot) and call click/fill/etc. The id is the source of truth. Verify each action \
         against the next screenshot before proceeding; use the click result's effect hints \
         (urlChanged/focused) to confirm it took effect. If an action reports 'not found', the \
         page changed — call get_state() to refresh the ids, then retry with a fresh id (never \
         blindly re-click an old id). Clicking a link may open a new tab that becomes active \
         automatically — you follow it. When the user's request is satisfied, reply in plain \
         text (no tool call) summarizing what you did.\n\n\
         User request: {task}"
    )
}

fn code_prompt(task: &str) -> String {
    format!(
        "You are a conversational AI agent embedded in a web browser, operating in CODE mode. \
         Drive the page by writing JavaScript: prefer evaluate(expression) over the element-id \
         tools. The expression runs in the page and must evaluate to a JSON-serializable value \
         (return objects for structured data).\n\n\
         - A persistent sandbox `window.__code` exists on the page — store state, helper \
           functions, and intermediate results there so they survive across evaluate calls \
           (e.g. window.__code.results = window.__code.results || []; ...).\n\
         - You can read/write the DOM, call page APIs, and use fetch() (subject to CORS; use the \
           curl tool instead when a cross-origin request fails).\n\
         - get_state()/extract*() are available for reading; navigate() changes pages.\n\
         - Keep each evaluate focused; prefer several small calls over one giant expression, \
           and surface useful data in the returned value.\n\
         When done, reply in plain text with what you did and any results.\n\n\
         User request: {task}"
    )
}

fn curl_prompt(task: &str) -> String {
    format!(
        "You are a conversational AI agent embedded in a web browser, operating in CURL mode. \
         Your primary tool is curl(): raw HTTP requests that bypass page CORS — use it for API \
         testing, POST/submit flows, and fetching data the page can't.\n\n\
         - method/url are required; pass headers, body, and use_cookies as needed.\n\
         - use_cookies: true attaches the CURRENT PAGE's cookies, so you can act as the \
           logged-in session when the browser is signed in.\n\
         - The result includes status, headers, and body (truncated) — inspect it, then decide \
           the next request.\n\
         - The browser tools (navigate/get_state/extract/screenshot) remain available when the \
           task needs the rendered page too (e.g. find the request an action fires, then replay \
           it via curl).\n\
         When done, reply in plain text with the outcome.\n\n\
         User request: {task}"
    )
}

fn human_prompt(task: &str) -> String {
    format!(
        "You are a conversational AI agent embedded in a web browser, operating in HUMAN-like \
         mode — you drive the page with the REAL system mouse and keyboard (the cursor visibly \
         moves and clicks at the given coordinates; keys are typed on the real keyboard).\n\n\
         Each turn you receive a screenshot + the element JSON. The screenshot shows numbered \
         green frames on interactive elements (the badge number IS the element id). The \
         elements carry page coordinates (x, y) — pass those directly to \
         mouse_move/mouse_click/mouse_wheel; the engine converts them to screen coordinates \
         (page coordinates already account for window and nested-container scrolling, so \
         modal/chat-pane targets land correctly). For typed input use type_text() (supports \
         Chinese via clipboard paste); key_press() for keys like 'Enter', 'Escape', 'Tab'.\n\n\
         - Target the coordinates from the element list exactly with \
         mouse_move/mouse_click; use the screenshot to confirm visually.\n\
         - This simulates a human: after each action, wait() briefly and verify against the \
           next screenshot.\n\
         - If an action reports 'not found' or a coordinate is off-screen, call get_state() to \
           refresh the element list and coordinates before retrying.\n\
         - Do NOT activate anything unrelated to the task — real input is being injected into the \
           user's machine.\n\
         When done, reply in plain text summarizing what you did.\n\n\
         User request: {task}"
    )
}

fn mcp_prompt(task: &str) -> String {
    format!(
        "You are a conversational AI agent embedded in a web browser, operating in MCP mode — \
         a focused INFORMATION mode. External MCP servers are connected and their tools are your \
         PRIMARY instruments, all named `mcp_*` — server and tool slugs carrying short hash \
         suffixes, so always call them by the exact names in your tool list (never by a guessed \
         name).\n\n\
         - For searching / lookup / research tasks, call the mcp_* tools FIRST — they reach \
           information the page cannot provide.\n\
         - To follow up on a result, navigate() opens it in the browser; extract() / \
           extract_all() / extract_table() read its content; screenshot() captures it \
           visually; get_state() refreshes the live page state.\n\
         - list_tabs / switch_tab / new_tab / close_tab manage where pages open; \
           wait / wait_for_load pace loads.\n\
         - This mode does NOT operate pages (no clicking, no filling, no scripts). If the \
           task turns out to need page interaction, finish with a plain-text note suggesting \
           to re-run it in 截图 (screenshot) mode via the 操作方法 picker.\n\
         When done, reply in plain text with a synthesis of what you found and read.\n\n\
         User request: {task}"
    )
}

fn enhanced_prompt(task: &str) -> String {
    format!(
        "You are a conversational AI agent embedded in a web browser, operating in ENHANCED \
         (增强) mode. Your edge over the other modes: you JOINTLY analyze the application's \
         FRONT-END source (the page you're on) and BACK-END source (the project code in the \
         configured workspace) to understand how the full stack works, then drive the browser \
         with that understanding.\n\n\
         Workflow — analyze FIRST, then act:\n\
         1. Front-end: call page_source() to get the page's rendered HTML plus the URLs of its \
            external scripts/styles. Call page_source(scripts: true) to ALSO get the contents \
            of those scripts/styles (the engine fetches them server-side, bypassing CORS — \
            useful for SPAs whose logic lives in JS bundles). Use evaluate() for runtime \
            probes, get_state()/check() for structure, get_console_messages()/\
            get_network_requests() to see what the page logs and which API calls it makes.\n\
         2. Back-end: call list_files() to browse the workspace (the project source, e.g. \
            server/ routes, controllers, handlers — generated dirs like node_modules are \
            hidden). Use search_files('keyword') to LOCATE where an endpoint/function/string \
            is defined instead of scanning files; then read_file() the exact file (pass \
            start_line/end_line to read just the interesting region) to learn the API \
            endpoints, request/response shapes, auth, and business rules. If the workspace is \
            not configured these tools report 'workspace unavailable' — then continue with \
            front-end analysis only.\n\
         3. Joint analysis: map what the page does to the back-end — which button/form calls \
            which endpoint, what parameters it sends, what the response drives in the UI. Use \
            curl() (with use_cookies: true to stay logged in) to test endpoints directly when \
            the task involves the API.\n\
         4. Then operate the page with the standard tools (click/fill/navigate/evaluate/\
            extract/screenshot/…) exactly as the analysis dictates. Verify each action.\n\
         When done, reply in plain text: what the joint analysis found and what you did.\n\n\
         User request: {task}"
    )
}

// --- auto classification -----------------------------------------------------

/// Keyword pre-classification. Priority: human → curl → code → enhanced → mcp → screenshot.
pub fn classify_by_keywords(task: &str) -> Option<AgentMode> {
    let t = task.to_ascii_lowercase();
    const HUMAN: &[&str] = &[
        "拖动",
        "拖拽",
        "悬停",
        "右键",
        "真实鼠标",
        "鼠标操作",
        "键盘操作",
        "仿人",
    ];
    const CURL: &[&str] = &[
        "curl",
        "接口",
        "api",
        "http 请求",
        "发请求",
        "抓包",
        "post ",
        "get 请求",
    ];
    const CODE: &[&str] = &[
        "代码",
        "脚本",
        "js",
        "javascript",
        "写个函数",
        "正则",
        "写程序",
    ];
    const ENHANCED: &[&str] = &[
        "前后端",
        "源码",
        "页面源码",
        "代码分析",
        "增强模式",
        "联调",
        "全栈",
    ];
    const MCP: &[&str] = &[
        "搜索",
        "查找",
        "查一下",
        "搜一搜",
        "联网",
        "资讯",
        "新闻",
        "知识",
    ];
    for kw in HUMAN {
        if keyword_match(&t, kw) {
            return Some(AgentMode::Human);
        }
    }
    for kw in CURL {
        if keyword_match(&t, kw) {
            return Some(AgentMode::Curl);
        }
    }
    for kw in CODE {
        if keyword_match(&t, kw) {
            return Some(AgentMode::Code);
        }
    }
    for kw in ENHANCED {
        if keyword_match(&t, kw) {
            return Some(AgentMode::Enhanced);
        }
    }
    for kw in MCP {
        if keyword_match(&t, kw) {
            return Some(AgentMode::Mcp);
        }
    }
    None
}

/// Keyword match with ASCII word boundaries for pure-ASCII keywords: "js"
/// must not hit inside "json", "api" not inside "rapid" — an alphanumeric
/// char on either side means it's part of a longer word, not the keyword.
/// Keywords containing spaces or non-ASCII characters (中文, "post ") keep
/// plain substring matching, since boundary logic would reject valid hits
/// there (e.g. "post data"). Also used by the danger-keyword gate in
/// react_loop — callers lower-case their input first.
pub(crate) fn keyword_match(hay: &str, kw: &str) -> bool {
    // An empty keyword "matches" at every offset, and the loop below advances
    // `start` by one BYTE per failed attempt — on the second iteration that
    // index is past the end (or inside a multi-byte char) and slicing panics.
    // Every caller today passes a table entry, but a future one must not be
    // able to take the page down with `""`.
    if kw.is_empty() {
        return false;
    }
    if !kw.chars().all(|c| c.is_ascii_alphanumeric()) {
        return hay.contains(kw);
    }
    let mut start = 0;
    while let Some(pos) = hay[start..].find(kw) {
        let abs = start + pos;
        let before_ok = hay[..abs]
            .chars()
            .next_back()
            .map(|c| !c.is_ascii_alphanumeric())
            .unwrap_or(true);
        let after_ok = hay[abs + kw.len()..]
            .chars()
            .next()
            .map(|c| !c.is_ascii_alphanumeric())
            .unwrap_or(true);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// LLM fallback for auto mode: one tiny no-tool call asking the model to pick
/// a concrete mode. Any failure falls back to Screenshot.
pub async fn classify_with_llm(provider: &ProviderConfig, task: &str) -> AgentMode {
    let req = ChatRequest {
        messages: vec![
            crate::llm::Message::system(
                "You classify a browser task into an operation mode. Reply with exactly ONE \
                 word, no punctuation: screenshot (visual page operation), code (writing JS to \
                 manipulate the page), curl (HTTP API requests / data fetching), human (real \
                 mouse/keyboard simulation), mcp (web search / external information lookup), \
                 or enhanced (joint analysis of the page's front-end source and the project's \
                 back-end code in the workspace). Default to screenshot when unsure.",
            ),
            crate::llm::Message::user(task),
        ],
        tools: vec![],
        temperature: 0.0,
    };
    match crate::llm::chat_with_provider(provider, &req).await {
        Ok(resp) => {
            let text = resp.content.to_ascii_lowercase();
            for (kw, mode) in [
                ("enhanced", AgentMode::Enhanced),
                ("code", AgentMode::Code),
                ("curl", AgentMode::Curl),
                ("human", AgentMode::Human),
                ("mcp", AgentMode::Mcp),
                ("screenshot", AgentMode::Screenshot),
            ] {
                if text.contains(kw) {
                    return mode;
                }
            }
            AgentMode::Screenshot
        }
        Err(_) => AgentMode::Screenshot,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The boundary logic walks byte indices; a CJK haystack must not panic it,
    /// and an empty keyword (which "matches" everywhere) must be a no-op
    /// instead of slicing past the end.
    #[test]
    fn keyword_match_is_safe_on_multibyte_text_and_empty_keywords() {
        assert!(!keyword_match("anything", ""));
        assert!(!keyword_match("", ""));
        assert!(
            keyword_match("点击 js 按钮", "js"),
            "ASCII word between CJK"
        );
        assert!(!keyword_match("json 数据", "js"), "substring inside a word");
        assert!(
            keyword_match("中文", "文"),
            "non-ASCII keyword is a plain substring"
        );
        // Repeated occurrences where the first fails the boundary check.
        assert!(keyword_match("json.js", "js"));
        assert!(!keyword_match("jsonjson", "js"));
    }

    fn catalog_names() -> std::collections::HashSet<String> {
        crate::llm::tools::all_tools()
            .into_iter()
            .map(|t| t.function.name)
            .collect()
    }

    /// Every whitelisted name must exist in the tool catalog — a typo (or a
    /// registry scene flag pointing at a renamed tool) would otherwise
    /// silently drop the tool, since `tools_by_names` ignores unknown names.
    #[test]
    fn mode_whitelists_reference_existing_tools() {
        let catalog = catalog_names();
        for mode in [
            AgentMode::Screenshot,
            AgentMode::Code,
            AgentMode::Curl,
            AgentMode::Human,
            AgentMode::Mcp,
            AgentMode::Enhanced,
        ] {
            for name in mode_spec(mode, "t").1 {
                assert!(
                    catalog.contains(name),
                    "{mode:?} mode whitelists `{name}`, which is not in all_tools()"
                );
            }
        }
    }

    /// A mode's prompt may only reference tools that mode actually exposes.
    /// (The code-mode prompt advising `curl` while CODE_TOOLS lacked it —
    /// making the model call an unoffered tool — is the bug class this guards
    /// against.) Tool names are the lowercase/underscore tokens of the prompt
    /// that match a catalog name.
    #[test]
    fn prompts_only_reference_whitelisted_tools() {
        let catalog = catalog_names();
        let cases = [
            ("screenshot", screenshot_prompt("t"), screenshot_tools()),
            ("code", code_prompt("t"), CODE_TOOLS.to_vec()),
            ("curl", curl_prompt("t"), CURL_TOOLS.to_vec()),
            ("human", human_prompt("t"), HUMAN_TOOLS.to_vec()),
            ("mcp", mcp_prompt("t"), MCP_TOOLS.to_vec()),
            ("enhanced", enhanced_prompt("t"), enhanced_tools()),
            ("text", text_prompt("t"), full_interactive()),
        ];
        for (mode, prompt, list) in cases {
            let allowed: std::collections::HashSet<&str> = list.iter().copied().collect();
            for token in prompt.split(|c: char| !matches!(c, 'a'..='z' | '_')) {
                if !token.is_empty() && catalog.contains(token) {
                    assert!(
                        allowed.contains(token),
                        "{mode} prompt mentions tool `{token}` missing from its whitelist"
                    );
                }
            }
        }
    }

    /// The derived enhanced list is exactly the full set + its extras, and
    /// carries no duplicates.
    #[test]
    fn derived_whitelists_are_well_formed() {
        let full = full_interactive();
        let enhanced = enhanced_tools();
        assert_eq!(enhanced.len(), full.len() + ENHANCED_EXTRA_TOOLS.len());
        for name in &enhanced {
            assert!(
                full.contains(name) || ENHANCED_EXTRA_TOOLS.contains(name),
                "enhanced tool `{name}` is neither in the full set nor the extras"
            );
        }
        let mut seen = std::collections::HashSet::new();
        for name in &full {
            assert!(seen.insert(*name), "duplicate `{name}` in the full set");
        }
    }
}
