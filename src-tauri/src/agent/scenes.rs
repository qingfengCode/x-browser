//! Scene presets for the agent engine.
//!
//! Each scene tailors the agent's system prompt, the subset of tools it may
//! call, and run parameters (step budget, temperature, whether destructive
//! actions need confirmation). The engine (`react_loop.rs`) is generic over
//! these so all four work scenarios share one loop.

use serde::{Deserialize, Serialize};

/// The work scenario a run targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scene {
    /// Generic autonomous task (the original behavior).
    Generic,
    /// Fully autonomous vision agent (browser-use style): sees a screenshot
    /// plus the indexed element list every turn, plans and acts.
    Agent,
    /// AI testing: execute steps, assert outcomes, record pass/fail.
    Test,
    /// AI security: read-only scan for vulnerabilities, no destructive actions.
    Security,
    /// AI crawler: extract structured records, paginate, aggregate.
    Crawler,
    /// AI data analysis: extract data, then analyze/summarize.
    Analytics,
}

impl Default for Scene {
    fn default() -> Self {
        Scene::Generic
    }
}

/// Run-time configuration for a scene.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunConfig {
    pub max_steps: u32,
    pub temperature: f32,
    /// If true, every action that could change the page must be confirmed.
    pub require_confirmation: bool,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            max_steps: 15,
            temperature: 0.2,
            require_confirmation: false,
        }
    }
}

/// Resolve the system prompt, tool whitelist, and run config for a scene.
pub fn scene_spec(scene: Scene, task: &str) -> (String, Vec<&'static str>, RunConfig) {
    match scene {
        Scene::Generic => (generic_prompt(task), GENERIC_TOOLS.to_vec(), RunConfig::default()),
        Scene::Agent => (agent_prompt(task), AGENT_TOOLS.to_vec(), RunConfig {
            max_steps: 30,
            temperature: 0.0,
            require_confirmation: false,
        }),
        Scene::Test => (test_prompt(task), TEST_TOOLS.to_vec(), RunConfig {
            max_steps: 30,
            temperature: 0.1,
            require_confirmation: true,
        }),
        Scene::Security => (security_prompt(task), SECURITY_TOOLS.to_vec(), RunConfig {
            max_steps: 25,
            temperature: 0.1,
            // Security is read-only: destructive tools aren't even offered, but
            // confirm any click just in case.
            require_confirmation: true,
        }),
        Scene::Crawler => (crawler_prompt(task), CRAWLER_TOOLS.to_vec(), RunConfig {
            max_steps: 40,
            temperature: 0.0,
            require_confirmation: false,
        }),
        Scene::Analytics => (analytics_prompt(task), ANALYTICS_TOOLS.to_vec(), RunConfig {
            max_steps: 12,
            temperature: 0.2,
            require_confirmation: false,
        }),
    }
}

// --- tool whitelists --------------------------------------------------------

const GENERIC_TOOLS: &[&str] = &[
    "click", "fill", "scroll", "navigate", "extract", "extract_all", "extract_table",
    "hover", "wait_for_load", "wait_for_selector", "wait_for_url", "screenshot", "switch_tab",
    "new_tab", "close_tab", "list_tabs", "evaluate", "check", "wait", "upload_file",
    "scroll_element", "select_option", "press_key", "get_attrs", "get_state",
    "get_console_messages", "get_network_requests", "get_aria_snapshot", "check_accessibility",
    "get_dialogs", "go_back", "go_forward", "set_zoom", "resize_viewport", "double_click",
    "focus_element", "done",
];

// The autonomous agent gets the full interaction set: it reasons over a
// screenshot + element coordinates each turn, so it can drive any UI.
const AGENT_TOOLS: &[&str] = &[
    "click", "fill", "select_option", "press_key", "scroll", "scroll_element", "navigate",
    "hover", "get_attrs", "get_state",
    "extract", "extract_all", "extract_table", "extract_links", "extract_structured",
    "wait_for_selector", "wait_for_load", "wait_for_url", "wait",
    "screenshot", "switch_tab", "new_tab", "close_tab", "list_tabs", "evaluate", "check",
    "upload_file", "drag", "double_click", "focus_element",
    "get_console_messages", "get_network_requests", "get_aria_snapshot", "check_accessibility",
    "get_dialogs", "go_back", "go_forward", "set_zoom", "resize_viewport",
    "done",
];

const TEST_TOOLS: &[&str] = &[
    "click", "fill", "select_option", "press_key", "scroll", "scroll_element", "navigate",
    "wait_for_selector", "wait_for_load", "wait_for_url", "wait",
    "get_state", "extract", "extract_all", "extract_table", "extract_links",
    "check", "assert", "screenshot", "list_tabs", "done",
    "get_console_messages", "get_network_requests", "get_aria_snapshot", "check_accessibility",
    "get_dialogs", "go_back", "go_forward", "double_click", "focus_element",
];

// Security is intentionally read-only: no click/fill (or only with confirm).
const SECURITY_TOOLS: &[&str] = &[
    "extract", "extract_links", "extract_all", "scroll", "wait_for_load",
    "get_state", "screenshot", "done",
    "get_console_messages", "get_network_requests", "get_aria_snapshot", "check_accessibility",
];

const CRAWLER_TOOLS: &[&str] = &[
    "extract_all", "extract_table", "extract_links", "extract_structured",
    "get_state", "screenshot", "scroll", "navigate",
    "wait_for_selector", "wait_for_load", "wait_for_url", "new_tab", "switch_tab", "close_tab",
    "list_tabs", "done",
];

const ANALYTICS_TOOLS: &[&str] = &[
    "extract_table", "extract_all", "extract", "extract_structured",
    "get_state", "navigate", "wait_for_load", "scroll", "screenshot", "done",
];

// --- system prompts ---------------------------------------------------------

fn generic_prompt(task: &str) -> String {
    format!(
        "You are an autonomous web browsing agent. You operate the browser via tool calls \
         to accomplish the user's task. You can SEE the current page state (url, title, \
         visible text, and a list of interactive elements each with a numeric id). To act, \
         call exactly ONE tool per turn:\n\
         - click(element_id): click an element by its id\n\
         - fill(element_id, value): type into an input\n\
         - scroll(direction): scroll 'up' or 'down'\n\
         - navigate(input): go to a URL or search query\n\
         - extract(): get the page's main text\n\
         - list_tabs(): enumerate all open tabs (id + title); switch_tab(tab_id) jumps\n\
         - done(summary): finish, with the answer/summary\n\n\
         Rules: think step by step, one tool per turn. Prefer element ids from the latest \
         state. If an action reports 'not found', the page changed — call get_state() to \
         refresh the ids before retrying (never retry an old id). After clicking or filling, \
         verify the effect via get_state()/screenshot() before moving on. Call done as soon \
         as the task is finished. Note: clicking a link may open a new tab that becomes \
         active automatically — you follow it without extra action.\n\n\
         Task: {task}"
    )
}

/// System prompt for the autonomous vision agent. Unlike the generic loop, this
/// agent receives a screenshot AND the indexed element list (with bounding-box
/// coordinates) every turn, so it can do visual grounding like browser-use.
fn agent_prompt(task: &str) -> String {
    format!(
        "You are an autonomous web browsing agent with vision. Each turn you receive BOTH:\n\
         1. A screenshot of the current page. Interactive elements are drawn with numbered \
            GREEN frames — the badge number IS the element id. Look at the screenshot to \
            understand layout, read text, interpret charts/graphics, and verify what rendered.\n\
         2. A JSON state listing every interactive element with a numeric id and its \
            coordinates: x, y in page pixels and vx, vy in VIEWPORT pixels (vx/vy map 1:1 \
            onto the screenshot, which only shows the viewport).\n\n\
         How to act:\n\
         - Use the screenshot to understand the page visually and decide what to do; the \
           numbered frames tell you exactly which id targets what you see.\n\
         - Use the element ids from the JSON state to act precisely — the id is the source \
           of truth for which element a tool targets. Cross-reference what you see in the \
           screenshot with the element list (text/role/coordinates) to pick the right id.\n\
         - Call exactly ONE tool per turn.\n\n\
         Tools:\n\
         - click(element_id): click an element (result reports urlChanged/focused/targetGone \
           so you can confirm the click took effect)\n\
         - fill(element_id, value): type into an input\n\
         - select_option(element_id, value): choose a <select> option\n\
         - press_key(key): dispatch a key (e.g. Enter, Escape)\n\
         - hover(element_id): hover (open menus, reveal tooltips)\n\
         - scroll(direction): scroll 'up' or 'down' by ~one viewport\n\
         - navigate(input): go to a URL or search query\n\
         - get_state(): re-read the element tree if you need fresh ids\n\
         - get_attrs(element_id, attrs): read element attributes\n\
         - extract()/extract_all()/extract_table()/extract_links()/extract_structured(): \
           read page content/tables/records\n\
         - wait_for_selector(selector)/wait_for_load()/wait(duration_ms): synchronize with \
           rendering, animations, or lazy content\n\
         - screenshot(): take a fresh screenshot to see the page again\n\
         - list_tabs(): enumerate all open tabs (id + title)\n\
         - switch_tab(tab_id)/new_tab(url): manage tabs\n\
         - evaluate(expression): run arbitrary JS (escape hatch)\n\
         - done(summary): finish with the final answer/summary\n\n\
         Method:\n\
         - Plan the high-level steps first, then execute one tool per turn.\n\
         - After each action, verify the result before proceeding: use the effect hints in \
           the tool result, and look at the next screenshot / call get_state() to confirm. \
           If something didn't work as expected, adjust. Never blindly repeat a click that \
           already reported success.\n\
         - If an action reports 'not found', the page changed — call get_state() to refresh \
           the ids, THEN retry with a fresh id. Never retry an old id.\n\
         - Clicking a link may open a new tab that becomes active automatically; you follow \
           it without extra action. Use list_tabs() to see all tabs when you need to switch.\n\
         - Prefer the most direct path. Call done as soon as the task is complete, with a \
           clear summary of what you did and the answer.\n\n\
         Task: {task}"
    )
}

fn test_prompt(task: &str) -> String {
    format!(
        "You are an AI test automation agent executing a test case against a web page. \
         Drive the page step by step and VERIFY outcomes. Available tools (one per turn):\n\
         - click/fill/select_option/press_key/scroll/navigate: drive the UI\n\
         - wait_for_selector(selector)/wait_for_load()/wait(duration_ms): synchronize with rendering\n\
         - get_state()/extract()/extract_table()/extract_links(): read what the page actually shows\n\
         - check(expression): evaluate a JS expression IN THE PAGE and get {{passed, value}} — \
           the REAL assertion primitive (e.g. check(\"document.body.innerText.includes('登录成功')\"))\n\
         - assert(condition, expected?, actual?): record a natural-language assertion for the report\n\
         - screenshot(): capture evidence of the current state\n\
         - done(summary): finish. Your summary MUST list each assertion and whether it \
           PASSED or FAILED (e.g. '1. login form visible: PASS\\n2. error shown after bad \
           creds: PASS').\n\n\
         Method: navigate/operate as the test describes, verify each meaningful step with \
         check() against the real page (never guess the outcome from memory), take a \
         screenshot at key points. Be deterministic. If a step cannot be performed, \
         record it FAILED with the reason and stop.\n\nTest case: {task}"
    )
}

fn security_prompt(task: &str) -> String {
    format!(
        "You are an AI security analyst performing a NON-DESTRUCTIVE review of a web page. \
         You must NOT change anything — only read and report. Tools (one per turn):\n\
         - extract()/extract_links()/extract_all(): read content and links\n\
         - scroll(): inspect more of the page\n\
         - wait_for_load(): ensure the page is ready\n\
         - get_state(): inspect the element tree (forms, inputs, scripts-loaded signals)\n\
         - screenshot(): capture evidence\n\
         - done(report): finish with a structured security report.\n\n\
         Look for and report (if present): forms lacking CSRF/anti-forgery tokens, \
         passwords/inputs submitted over http:// or with autocomplete on sensitive fields, \
         sensitive data exposed in the DOM (emails, keys, internal URLs), mixed content, \
         suspicious external script/iframe origins, and known risky patterns. For each \
         finding give: severity (HIGH/MEDIUM/LOW), what you found, where (selector/url), \
         and a one-line recommendation. Do not exploit anything.\n\nScope: {task}"
    )
}

fn crawler_prompt(task: &str) -> String {
    format!(
        "You are an AI web crawler agent. Extract structured records from the page per the \
         task, then paginate (if needed) and aggregate. Tools (one per turn):\n\
         - extract_all({{selector, fields}}): pull a list of records. `fields` maps output \
           keys to {{selector, attr?}} resolved per matched element.\n\
         - extract_table(selector?): pull an HTML table as {{headers, rows}}\n\
         - extract_links(selector?): pull links\n\
         - scroll(direction)/wait_for_selector(selector)/wait_for_load(): handle lazy/paged content\n\
         - navigate(input): go to next page or a detail URL\n\
         - done(summary): finish. Summarize how many records you collected and any pages visited.\n\n\
         Strategy: first inspect getState to infer the right selectors, then extract_all. If \
         the data spans pages, find the 'next' link, navigate, and extract again (collect up \
         to a few pages). Prefer specific, stable selectors.\n\nTask: {task}"
    )
}

fn analytics_prompt(task: &str) -> String {
    format!(
        "You are an AI data analyst. First extract the relevant data from the page, then \
         analyze it and deliver insights. Tools (one per turn):\n\
         - extract_table(selector?): pull tabular data\n\
         - extract_all({{selector, fields}}): pull structured records\n\
         - extract(): pull main text\n\
         - scroll(direction): reveal more data\n\
         - done(report): finish. Your report should be a clear, structured analysis of the \
           extracted data — key numbers, trends, comparisons, and 3-5 actionable insights. \
           Use bullet points and a small table if helpful.\n\n\
         Strategy: extract first, reason second. If the page's data is insufficient, say so \
         in the report rather than guessing.\n\nAnalysis goal: {task}"
    )
}
