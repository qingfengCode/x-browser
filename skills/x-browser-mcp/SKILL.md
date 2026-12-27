---
name: x-browser-mcp
description: Operating recipes for controlling X-Browser through its MCP server (52 tools: navigate, click, fill, extract, screenshot, network debugging, tabs, local file upload/download, user skills). Use whenever the user asks to open/browse pages, fill or submit forms, log in, scrape or extract web data, take page screenshots, test/debug a page, check accessibility, or automate anything in a real browser via the x-browser MCP connection. 当用户要求浏览网页、填写表单、登录、抓取/提取网页数据、截图、测试或调试页面、做浏览器自动化时使用本技能。
---

# X-Browser MCP Operating Guide

You are driving a real browser through the x-browser MCP server. Individual tool descriptions explain each tool; this guide teaches the workflows — which tool to reach for, in what order, and the traps.

## The core loop: state → id → act → re-state

Every element in `get_page_state` carries a numeric `id`; action tools (`click_element`, `fill_element`, `select_option`, `hover_element`, `focus_element`, `double_click`) take that id — never a CSS selector.

Element ids go **stale after any DOM change** (navigation, click that re-renders, SPA route change). After acting, re-acquire ids before the next action:

- Same page, element visible in the state you already have → reuse the id only if nothing re-rendered.
- Need one element by description → `find_element` (queries the live index; `by: text|role|selector`).
- Element may be below the fold / lazy-loaded → `locate_element` (auto-scrolls and scans the whole page, returns the CURRENT id ready to use).
- Huge list/table where the state's element list hit its cap → `zoom_region` on that region enumerates everything with usable ids.
- You only need the semantic structure, or the page is very large → `get_aria_snapshot` (Playwright-style tree, cheaper than full state; actionable nodes are tagged with ids).

Never guess an id or reuse one across a re-render: a wrong-but-existing id silently hits the wrong element.

## After every action: wait, then verify

Page updates are asynchronous. A click returning success says nothing about the outcome. The verification loop:

1. Act (`click_element` / `fill_element` / `navigate` / `search_page`).
2. Wait for the **specific** signal, not just time:
   - outcome appears as text (toast, error, updated value) → `wait_for_text`
   - outcome is an element appearing/disappearing → `wait_for_selector`
   - SPA/data-driven page → `wait_for_network_idle` (check `idle: true`) before asserting or extracting
   - full navigation → `wait_for_load`
3. Verify the result (re-state / `wait_for_text` / `extract_text`), then `screenshot` as evidence when the user needs proof.

## Choosing extraction tools

| Need | Tool |
|---|---|
| Article/main text | `extract_text` |
| An HTML table as `{headers, rows}` | `extract_table` |
| All links on the page | `extract_links` |
| A list of records from a listing page | `extract_all` (one selector per record) |
| Custom fields per record (`{key: {selector, attr}}`) | `extract_structured` |
| Find text on page (highlight + jump) | `find_in_page` |
| Anything the above can't express | `evaluate` (arbitrary JS, returns JSON) |

Paginated scraping: extract current page → act on the "next" control → wait (`wait_for_network_idle` / `wait_for_text`) → extract again. Don't extract before the wait confirms the new page rendered.

## Page obstacles

- Cookie banners / consent walls / modals covering elements (actions report the element as covered) → `dismiss_overlay` FIRST; it clicks the accept/close/reject control (EN + 中文).
- Native JS dialogs (`alert`/`confirm`/`prompt`) block interaction → preset answers with `set_dialog_response` (bool for confirm, string for prompt, `null` = native); `get_dialogs` shows what already fired.
- Search: `search_page` types into the site's own search box and submits (one call = locate → fill → Enter → wait). `navigate` accepts a URL **or** a plain search query.

## Tabs

`tab_id` is optional everywhere — omit it to act on the active tab. `list_tabs` first when unsure; `new_tab` (becomes active), `switch_tab` (by id / index / title-url prefix), `close_tab`.

## Confirmation gate — blocked ≠ failed

Mutating tools may return a message like `MCP 执行模式为「手动」：所有改动操作需在浏览器中确认` or `…「白名单」：该工具未在白名单中`. This is the execution-mode gate, **not an error**: the call is waiting for the human to approve it in the browser window. Tell the user to confirm there, then read the tool's actual result. Do not retry in a loop and do not switch tools.

## User skills

Skills selected in the browser's MCP settings are exposed two ways:

- **MCP prompts** — `prompts/list` shows each exposed skill (`name` is the skill id, `title` is its display name, `description` is its description); `prompts/get` returns its instructions.
- **`load_skill` tool** — call without arguments to list exposed skills (`id`, `name`, `description`); call with `name` (skill id or name) to retrieve `{id, name, description, content}`. If the user refers to a saved skill by name, load it and follow its steps.

Skills are read-only templates; they do not execute actions themselves.

## Local file upload / download

Only available in **local mode** (server bound to loopback); a LAN-bound server rejects them.

- `upload_file` — upload a local file (absolute `path`, max 20MB) into an `<input type=file>` by `element_id`. **Always asks the user to confirm in the browser** before reading the file; do not retry while the dialog is open.
- `download` — download an http(s) `url` (optional `filename`) into the local downloads folder; carries the current tab's cookies so authenticated exports work. Returns the saved path and byte count. Mutating-tool exec mode rules apply; dangerous URLs always ask.
- `list_downloads` — list files already in the downloads folder, newest first.

## Credentials and real input

The MCP surface has **no secret/credential tool**. For logins: fill normal fields with `fill_element`. For passwords, prefer having the user type it in the browser window over putting it in the conversation. `clear_site_data` resets a site (cookies + storage); `all: true` wipes the WHOLE profile — treat as destructive.

Keyboard input, three tiers:

- Named key to the focused element on the page (Enter, Tab, Escape) → `press_key`
- OS-level real typing (CJK/emoji go via clipboard) → `type_text` — the window auto-focuses; warn the user not to touch mouse/keyboard while it types
- OS-level key combo (`ctrl+a`, `shift+home`) → `key_press` — window/OS-level chords (`win+...`, `alt+f4`, `ctrl+w`, `ctrl+esc`) are refused; destructive focused targets still confirm

For input fields, `fill_element` beats all of these.

## Debugging a page

`get_console_messages` and `get_network_requests` require automation capture to be on: `set_automation` is a plain external on/off switch (capture is active when either your external switch is on OR an agent run's own capture count is non-zero — `run_agent_task` enables capture for its own run automatically, and `set_automation(false)` turns off only your external switch without stopping an active agent run's capture). Turn your manual switch off when your session ends so manual browsing isn't left with extra capture on. For one request's full detail (method, url, status, request body, response body), take its `rid` from `get_network_requests` into `get_request_detail` — the definitive way to debug API-driven pages. `check_accessibility` for axe-style violations; `resize_viewport` + `screenshot` (crops to the emulated viewport) for responsive checks.

## When to delegate to the built-in agent

Long, repetitive, multi-step flows → one `run_agent_task` call instead of dozens of manual steps. Its result is `{outcome, summary, steps}` where `outcome` is only `completed`/`cancelled`/`error` — the engine does NOT judge task success. Read `summary` yourself and verify (re-state / screenshot) before telling the user it worked. Use manual step-by-step control whenever you need to observe, gather evidence, or keep precision; delegate when the user just wants an end result.
