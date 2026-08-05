//! Tool definitions the agent can call to operate the browser.
//!
//! The full catalog is built once via [`all_tools`]; scene engines select a
//! subset via [`tools_by_names`]. Each tool mirrors an injected bridge function
//! (see `injection/agent_bridge.js`) or an engine-implemented action (assert,
//! screenshot, get_state).

use serde_json::json;

use super::provider::{Tool, ToolFunction};

/// The complete tool catalog.
pub fn all_tools() -> Vec<Tool> {
    vec![
        // --- generic interaction ---
        t("click",
          "Click an interactive element by its numeric id from get_state()'s element list. The result reports observable effects (urlChanged/focused/targetGone) so you can confirm the click actually worked. If it reports 'not found', the page changed — call get_state() for fresh ids before retrying (do NOT blindly re-click old ids).",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"],"description":"The stable numeric id from get_state()'s elements list." } },"required":["element_id"] })),
        t("fill",
          "Type text into an input element (input/textarea/search), identified by its numeric id. If it reports 'not found', the page changed — call get_state() for fresh ids first.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] }, "value":{ "type":"string","description":"The text to type." } },"required":["element_id","value"] })),
        t("select_option",
          "Choose an option in a <select> dropdown. Match by `value` first, or by the option's visible text via `label` (labels often differ from values, e.g. \"United States\" vs \"us\").",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] }, "value":{ "type":"string","description":"The option's value attribute." }, "label":{ "type":"string","description":"The option's visible text (matched when value fails)." } },"required":["element_id"] })),
        t("press_key",
          "Dispatch a key event (e.g. 'Enter', 'Escape') on the focused element.",
          json!({ "type":"object","properties":{ "key":{ "type":"string" } },"required":["key"] })),
        t("scroll",
          "Scroll the page up or down by most of a viewport.",
          json!({ "type":"object","properties":{ "direction":{ "type":"string","enum":["up","down"] } },"required":["direction"] })),
        t("scroll_element",
          "Scroll an inner scroll container (modal, chat pane, overflow box) by a pixel amount. `dy` positive scrolls down.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"],"description":"Id of the scroll container from the page state." }, "dy":{ "type":"number","description":"Vertical pixels to scroll (positive = down)." }, "dx":{ "type":"number","description":"Horizontal pixels to scroll (optional)." } },"required":["element_id","dy"] })),
        t("navigate",
          "Navigate the active tab to a URL or search query.",
          json!({ "type":"object","properties":{ "input":{ "type":"string" } },"required":["input"] })),
        // --- extraction ---
        t("extract",
          "Return the main article text of the current page.",
          json!({ "type":"object","properties":{} })),
        t("extract_all",
          "Extract a list of records from a list page. `fields` maps output keys to {selector, attr?} resolved per element matching `selector`.",
          json!({ "type":"object","properties":{ "selector":{ "type":"string","description":"CSS selector for each record container." }, "fields":{ "type":"object","description":"Map of output key -> {selector, attr?}." } },"required":["selector","fields"] })),
        t("extract_table",
          "Extract an HTML <table> to {headers, rows}. Optional selector defaults to the first table.",
          json!({ "type":"object","properties":{ "selector":{ "type":"string" } } })),
        t("extract_links",
          "Extract all links on the page (optionally scoped by a selector) as [{text, href}].",
          json!({ "type":"object","properties":{ "selector":{ "type":"string" } } })),
        t("get_state",
          "Return the compact page state: url, title, visible text, and the list of interactive elements (each with a numeric id). Element ids are stable across scrolls and small re-renders, but change when the page structure changes — re-call this whenever an action reports 'not found'. Each element has page coordinates (x, y) and viewport coordinates (vx, vy); vx/vy map 1:1 onto screenshots.",
          json!({ "type":"object","properties":{} })),
        // --- waiting ---
        t("wait_for_selector",
          "Wait until a CSS selector reaches a given state on the page. `state` ∈ attached (in DOM), visible (default), hidden (attached but hidden), detached (absent). Use for lazy-rendered content, loading spinners, and animations that remove elements.",
          json!({ "type":"object","properties":{ "selector":{ "type":"string" }, "timeout":{ "type":"number","description":"ms, default 8000" }, "state":{ "type":"string","enum":["attached","visible","hidden","detached"],"description":"Element state to wait for, default visible." } },"required":["selector"] })),
        t("wait_for_load",
          "Wait for the page to finish loading / settle.",
          json!({ "type":"object","properties":{ "timeout":{ "type":"number","description":"ms, default 15000" } } })),
        t("wait_for_url",
          "Wait until the page URL contains a substring (handles SPA navigations that never fire a full load). Returns {matched, url}.",
          json!({ "type":"object","properties":{ "url_substring":{ "type":"string","description":"Substring the URL must contain (e.g. '/cart' or 'example.com')." }, "timeout":{ "type":"number","description":"ms, default 10000" } },"required":["url_substring"] })),
        // --- test / security ---
        t("assert",
          "Record a test assertion. `condition` is a short natural-language statement of what should be true; `actual` is the observed value if you can read it. The engine evaluates plausible cases automatically; otherwise it logs the assertion for the report.",
          json!({ "type":"object","properties":{ "condition":{ "type":"string" }, "expected":{ "type":"string" }, "actual":{ "type":"string" } },"required":["condition"] })),
        t("check",
          "Verify a condition IN THE PAGE: evaluates a JavaScript expression and returns {passed, value}. `expression` must be truthy for PASS (e.g. \"document.querySelector('.cart-count').textContent === '3'\"). Use for real test assertions instead of guessing from memory.",
          json!({ "type":"object","properties":{ "expression":{ "type":"string","description":"A JS expression evaluating to the truthy/falsy result." } },"required":["expression"] })),
        t("screenshot",
          "Capture a screenshot of the current page and SEE it (the image is attached to your context). Interactive elements are drawn with numbered green frames matching get_state()'s element ids, and their viewport coordinates (vx, vy) map 1:1 onto the image. Use this to visually inspect the page, verify UI rendering, or capture evidence.",
          json!({ "type":"object","properties":{} })),
        // --- advanced interaction ---
        t("hover",
          "Hover over an element (trigger JS hover handlers, open dropdown menus, reveal tooltips). Note: CSS :hover styling needs a REAL pointer — use human mode for that.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] } },"required":["element_id"] })),
        t("upload_file",
          "Upload a file from the local disk into an <input type=file> element by its id. The file is read by the browser and sent to the page as a real File selection.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"],"description":"Id of the file input (hidden file inputs are listed in the page state)." }, "path":{ "type":"string","description":"Absolute local file path to upload (max 20MB)." } },"required":["element_id","path"] })),
        t("drag",
          "Drag an element onto another element (HTML5 drag & drop plus pointer-event fallback). Use for sliders, reordering lists, and drag-and-drop UIs.",
          json!({ "type":"object","properties":{ "from_id":{ "type":["string","number"],"description":"Id of the element to drag." }, "to_id":{ "type":["string","number"],"description":"Id of the drop target." } },"required":["from_id","to_id"] })),
        t("get_attrs",
          "Read attributes of an element by its id. Returns a map of attribute name to value.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] }, "attrs":{ "type":"array","items":{ "type":"string" } } },"required":["element_id","attrs"] })),
        t("extract_structured",
          "Extract a single structured record by CSS selector + field map. `fields` maps output keys to {selector, attr?} resolved relative to the selector.",
          json!({ "type":"object","properties":{ "selector":{ "type":"string" }, "fields":{ "type":"object" } },"required":["selector","fields"] })),
        // --- observability (console / network / a11y / dialogs) ---
        t("get_console_messages",
          "Read the page's recent console output (log/info/warn/error/debug) captured since automation started — the fastest way to see WHY a page or script misbehaves. Optionally filter by level ('error' for failures only). Check this after failed actions, form submissions, or any suspicious behavior.",
          json!({ "type":"object","properties":{
            "level":{ "type":"string","enum":["log","info","warn","error","debug"],"description":"Only return messages of this level (empty = all)." },
            "limit":{ "type":"number","description":"Max messages, default 50." }
          } })),
        t("get_network_requests",
          "Read the page's recent network activity (fetch/XHR with HTTP status, plus resource loads) captured since automation started. Filter by URL substring or status code (0 = failed/unfinished). Use to verify API calls, find 404s, or confirm a submission actually reached the server.",
          json!({ "type":"object","properties":{
            "url":{ "type":"string","description":"Only requests whose URL contains this substring." },
            "status":{ "type":"number","description":"Only requests with this HTTP status (0 = failed/unfinished)." },
            "limit":{ "type":"number","description":"Max requests, default 50." }
          } })),
        t("get_aria_snapshot",
          "Return the page's semantic (accessibility) tree: roles + accessible names, with element ids on actionable nodes. Use when you need to reason about page structure, headings, landmarks, or form fields that get_state()'s flat element list hides. Node count is capped (~400).",
          json!({ "type":"object","properties":{ "max_nodes":{ "type":"number","description":"Cap on tree nodes, default 400." } } })),
        t("check_accessibility",
          "Run an axe-style accessibility audit over the page (and same-origin iframes): images without alt, controls without accessible names, form fields without labels, duplicate ids, aria-hidden with focusable content. Returns a list of {rule, severity, target, detail}. Use to find and fix accessibility problems.",
          json!({ "type":"object","properties":{} })),
        t("get_dialogs",
          "List JS dialogs (alert/confirm/prompt) the page fired since automation started. Dialogs are auto-dismissed (confirm=false, prompt=null) so automation never blocks — read this to check what the page was asking.",
          json!({ "type":"object","properties":{} })),
        // --- navigation / viewport ---
        t("go_back",
          "Navigate the tab back in history (like the browser's back button). Use after following a link into a dead end or when a form post should return to the previous page.",
          json!({ "type":"object","properties":{} })),
        t("go_forward",
          "Navigate the tab forward in history (like the browser's forward button).",
          json!({ "type":"object","properties":{} })),
        t("set_zoom",
          "Set the page zoom factor (1.0 = 100%, range 0.25–3.0). Zooming out reveals more content; zooming in magnifies. Note it also changes innerWidth/innerHeight reported in get_state().",
          json!({ "type":"object","properties":{ "factor":{ "type":"number","description":"Zoom factor, e.g. 1.0, 1.25, 0.8." } },"required":["factor"] })),
        t("resize_viewport",
          "Emulate a viewport size for responsive/mobile testing: the page re-renders at width×height CSS px (letterboxed in the window), get_state() reports the emulated innerWidth/innerHeight, and screenshots capture exactly the emulated viewport. Pass width=0 to reset to the full window size.",
          json!({ "type":"object","properties":{
            "width":{ "type":"number","description":"Viewport width in CSS px (0 or omitted resets to full window)." },
            "height":{ "type":"number","description":"Viewport height in CSS px (0 or omitted resets to full window)." }
          },"required":["width","height"] })),
        // --- extra interactions ---
        t("double_click",
          "Double-click an element by its numeric id (select a word, open folders, activate media controls). Note: synthetic events don't trigger default link navigation — use click() for links.",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] } },"required":["element_id"] })),
        t("focus_element",
          "Move keyboard focus to an element by its numeric id WITHOUT clicking it (reveal focus styles, prepare a field for typing, expand dropdowns on focus).",
          json!({ "type":"object","properties":{ "element_id":{ "type":["string","number"] } },"required":["element_id"] })),
        // --- tab management ---
        t("switch_tab",
          "Switch to a different tab by its id (from list_tabs / get_page_state).",
          json!({ "type":"object","properties":{ "tab_id":{ "type":"string" } },"required":["tab_id"] })),
        t("new_tab",
          "Open a new browser tab. Optionally navigate it to a URL.",
          json!({ "type":"object","properties":{ "url":{ "type":"string" } } })),
        t("close_tab",
          "Close a browser tab by its id (from list_tabs). If the current tab is closed, the agent continues on the newly active tab.",
          json!({ "type":"object","properties":{ "tab_id":{ "type":"string","description":"Tab id; omit or empty to close the current tab." } } })),
        // --- escape hatch ---
        t("evaluate",
          "Execute arbitrary JavaScript on the page and return the result as JSON. Use as an escape hatch when other tools can't accomplish the task (e.g. reading computed styles, calling page APIs).",
          json!({ "type":"object","properties":{ "expression":{ "type":"string","description":"A JavaScript expression that evaluates to a JSON-serializable value." } },"required":["expression"] })),
        // --- HTTP (curl mode) ---
        t("curl",
          "Send a raw HTTP request (like curl) and return the status, headers, and body. Bypasses page CORS. Optionally send the current page's cookies (use_cookies: true) to act as the logged-in session. Use for API testing, POST requests, and fetching data the page can't.",
          json!({ "type":"object","properties":{
            "method":{ "type":"string","enum":["GET","POST","PUT","DELETE","PATCH","HEAD"],"description":"HTTP method, default GET." },
            "url":{ "type":"string","description":"Full URL to request." },
            "headers":{ "type":"object","description":"Extra request headers (name -> value)." },
            "body":{ "type":"string","description":"Request body (for POST/PUT/PATCH), e.g. JSON or form text." },
            "use_cookies":{ "type":"boolean","description":"True to attach the current page's cookies (keeps the browser session)." }
          },"required":["url"] })),
        // --- front-end / back-end source analysis (enhanced mode) ---
        t("page_source",
          "Return the current page's FRONT-END source: url, title, the rendered HTML (truncated to 60k chars), and the URLs of its external scripts and stylesheets. Use this to analyze how the page is built — layout, forms, inline logic, and which API endpoints it talks to. Call evaluate() to read a specific external script's content or probe runtime state.",
          json!({ "type":"object","properties":{} })),
        t("list_files",
          "List the files in the configured workspace directory (the project's BACK-END source): relative paths, recursively, with sizes. Use together with read_file to study the server code (routes, controllers, API handlers, configs) when analyzing a full-stack app. Reports 'workspace unavailable' when no workspace is configured.",
          json!({ "type":"object","properties":{
            "dir":{ "type":"string","description":"Optional subdirectory to list, relative to the workspace root." }
          } })),
        t("read_file",
          "Read a text file from the configured workspace directory (the project's BACK-END source) by its relative path. Pass start_line/end_line (1-based, inclusive) to read just a range of a large file instead of the whole thing; without a range the content is truncated to 40k chars. Reports 'workspace unavailable' when no workspace is configured.",
          json!({ "type":"object","properties":{
            "path":{ "type":"string","description":"Relative path inside the workspace, e.g. 'server/main.py' or 'src/api/routes.ts'." },
            "start_line":{ "type":"number","description":"First line to read (1-based), when reading a range." },
            "end_line":{ "type":"number","description":"Last line to read (inclusive)." }
          },"required":["path"] })),
        t("search_files",
          "Search the workspace source code (the project's BACK-END) for a keyword — case-insensitive text match, generated dirs (node_modules, dist, …) and binary files are skipped. Returns up to 60 matches as `path:line: text`. Use this INSTEAD of reading files one by one to LOCATE where an endpoint, function, or string is defined, then read_file() the exact region.",
          json!({ "type":"object","properties":{
            "query":{ "type":"string","description":"Keyword to find, e.g. a route path ('/api/login'), a function name, or a field." },
            "limit":{ "type":"number","description":"Max matches, default 60." }
          },"required":["query"] })),
        // --- human-like operation (real mouse/keyboard via native input) ---
        t("mouse_move",
          "Move the REAL system mouse cursor to a page coordinate (x, y from the element list / screenshot). The cursor visibly moves on screen.",
          json!({ "type":"object","properties":{
            "x":{ "type":"number","description":"Page x coordinate of the target point." },
            "y":{ "type":"number","description":"Page y coordinate of the target point." }
          },"required":["x","y"] })),
        t("mouse_click",
          "Move the REAL system mouse to a page coordinate and click it (left button by default). Coordinates come from the element list / screenshot.",
          json!({ "type":"object","properties":{
            "x":{ "type":"number","description":"Page x coordinate." },
            "y":{ "type":"number","description":"Page y coordinate." },
            "button":{ "type":"string","enum":["left","right","middle"],"description":"Default left." }
          },"required":["x","y"] })),
        t("mouse_wheel",
          "Move the REAL system mouse to a page coordinate and scroll the wheel there. Positive dy scrolls up, negative scrolls down.",
          json!({ "type":"object","properties":{
            "x":{ "type":"number","description":"Page x coordinate." },
            "y":{ "type":"number","description":"Page y coordinate." },
            "dy":{ "type":"number","description":"Wheel delta in lines; e.g. -3 scrolls down 3 clicks." }
          },"required":["x","y","dy"] })),
        t("mouse_drag",
          "Drag with the REAL system mouse: press the left button at (x1, y1), move through intermediate steps to (x2, y2), release. Use for sliders, drag-and-drop, and canvas drawing.",
          json!({ "type":"object","properties":{
            "x1":{ "type":"number","description":"Start page x coordinate." },
            "y1":{ "type":"number","description":"Start page y coordinate." },
            "x2":{ "type":"number","description":"End page x coordinate." },
            "y2":{ "type":"number","description":"End page y coordinate." },
            "steps":{ "type":"number","description":"Intermediate move steps (default 10, 2-50)." }
          },"required":["x1","y1","x2","y2"] })),
        t("key_press",
          "Press a key on the REAL keyboard (e.g. 'Enter', 'Escape', 'Tab', 'ArrowDown', 'a', '1'). Typed into whatever has real focus.",
          json!({ "type":"object","properties":{ "key":{ "type":"string","description":"Key name or single character." } },"required":["key"] })),
        t("type_text",
          "Type a string of text on the REAL keyboard (character by character, with Shift for capitals/punctuation). Lands wherever the real focus is.",
          json!({ "type":"object","properties":{ "text":{ "type":"string","description":"The text to type." } },"required":["text"] })),
        t("wait",
          "Pause for a specified duration (milliseconds) to let animations, AJAX, or lazy-loaded content settle.",
          json!({ "type":"object","properties":{ "duration_ms":{ "type":"number","description":"ms to wait, default 1000" } } })),
        // --- finish ---
        t("done",
          "Report that the task is finished, with a final answer/summary/report for the user.",
          json!({ "type":"object","properties":{ "summary":{ "type":"string" } },"required":["summary"] })),
    ]
}

/// Select a subset of tools by name (preserving catalog order). Unknown names
/// are ignored.
pub fn tools_by_names(names: &[&str]) -> Vec<Tool> {
    let all = all_tools();
    all.into_iter()
        .filter(|t| names.iter().any(|n| *n == t.function.name))
        .collect()
}

/// Back-compat: the original generic tool set.
pub fn browser_tools() -> Vec<Tool> {
    tools_by_names(&["click", "fill", "scroll", "navigate", "extract", "done"])
}

fn t(name: &str, description: &str, parameters: serde_json::Value) -> Tool {
    Tool {
        kind: "function".into(),
        function: ToolFunction {
            name: name.into(),
            description: description.into(),
            parameters,
        },
    }
}
