// What the address bar does with text — pure, so it is unit-tested.
//
// Four small jobs:
//
// 1. `displayUrl` — the form an address takes when it is suggested.
// 2. `completeAddress` — inline completion from browsing history: the typed
//    text grows into the most recent address that starts with it, the added
//    part selected so the next keystroke replaces it.
// 3. `splitAddress` — the site's name apart from the path after it, so the
//    bar can show WHERE you are (and whether that is https) at a glance.
// 4. `suggest` — what the dropdown lists for the typed text: bookmarks and
//    history, by address or by page title.

/** The form an address takes when it is SUGGESTED or COMPLETED: `https://`
 *  is dropped because it is the norm, `http://` stays so an insecure address
 *  is seen for what it is. Anything else is left alone. */
export function displayUrl(url: string): string {
  return url.replace(/^https:\/\//i, "");
}

/** Complete what was typed from browsing history (most recent first): the
 *  first address that STARTS with the typed text, case-insensitively.
 *
 *  Only input that can be the beginning of an address counts:
 *  - a single character, or anything with a space in it, is on its way to
 *    being a search query, and is left alone;
 *  - an address that is already complete (it is in the history as typed) is
 *    left alone too — typing `github.com` means `github.com`, not whichever
 *    longer page was visited most recently. The history keeps a site's front
 *    page as the page reported it, `github.com/`, slash and all, which nobody
 *    types: the two spellings are one address;
 *  - an explicit `https://` prefix is completed too, and kept in the result
 *    (the user asked for it).
 *
 *  Returns the address in full, or null when nothing starts with it. */
export function completeAddress(typed: string, history: readonly string[]): string | null {
  const raw = typed.trim();
  const q = raw.toLowerCase();
  if (q.length < 2 || /\s/.test(q)) return null;
  const explicitHttps = q.startsWith("https://");
  const probe = explicitHttps ? q.slice("https://".length) : q;
  if (!probe) return null;
  // Already a complete address of its own: leave it.
  if (history.some((url) => url.toLowerCase() === probe || url.toLowerCase() === `${probe}/`)) {
    return null;
  }
  for (const url of history) {
    if (url.toLowerCase().startsWith(probe)) {
      return explicitHttps ? `https://${url}` : url;
    }
  }
  return null;
}

/** The dropdown row Enter takes as soon as the list is up (see `suggest`):
 *  the first — but only while it is where `completeAddress` would have taken
 *  the same keystrokes. Anywhere else no row (`-1`), and Enter takes the
 *  typed text exactly as it does when there is no completion: a query with a
 *  space is on its way to the search engine even when a page's title contains
 *  it, and a match by title — or the first of several that merely CONTAIN the
 *  text — is picked with ↓, not by surprise. (Selecting it unconditionally sent
 *  Enter to a history page instead of the search.) */
export function rowForEnter(
  typed: string,
  suggestions: readonly Suggestion[],
  history: readonly string[],
): number {
  const first = suggestions[0];
  if (!first) return -1;
  const completion = completeAddress(typed, history);
  return completion !== null &&
    displayUrl(first.url).toLowerCase() === displayUrl(completion).toLowerCase()
    ? 0
    : -1;
}

/** A web address split for reading. */
export interface AddressView {
  /** `"http"` or `"https"`. */
  scheme: string;
  /** Host and port — the part that says who you are talking to. */
  host: string;
  /** Path, query and fragment. */
  rest: string;
  /** `https`: what travels to this site is encrypted. */
  secure: boolean;
}

/** A web address split for READING: the site's name apart from the path after
 *  it. Only http(s) pages read this way — anything else (`about:`, `file:`)
 *  has no site to emphasize and returns null. */
export function splitAddress(url: string): AddressView | null {
  let u: URL;
  try {
    u = new URL(url);
  } catch {
    return null;
  }
  if (u.protocol !== "http:" && u.protocol !== "https:") return null;
  return {
    scheme: u.protocol.slice(0, -1),
    host: u.host,
    rest: `${u.pathname}${u.search}${u.hash}`,
    secure: u.protocol === "https:",
  };
}

/** One address the dropdown offers for what was typed. */
export interface Suggestion {
  /** Where it is known from: the bookmarks, or the browsing history. */
  kind: "bookmark" | "history";
  url: string;
  /** The page's title — "" when the history never learned one. */
  title: string;
}

/** An address either source lists (a history entry, a bookmark). */
export interface KnownPage {
  url: string;
  title: string;
}

/** How many addresses the dropdown lists at most. */
const SUGGESTION_LIMIT = 8;

/** What the dropdown lists for the typed text: the bookmarks and the history
 *  (most recent first) whose address — or page title — contains it, best
 *  matches first:
 *
 *  - an address that STARTS with the text (the way an address is typed), then
 *    one that contains it, then a title that starts with it, then one that
 *    contains it;
 *  - within a class, history before bookmarks, each in the order it was given.
 *
 *  The first class is therefore exactly what `completeAddress` completes to,
 *  so pressing Enter on the first row goes where the inline completion would
 *  have taken the same keystrokes. An address listed twice is listed once. */
export function suggest(
  typed: string,
  history: readonly KnownPage[],
  bookmarks: readonly KnownPage[],
  limit = SUGGESTION_LIMIT,
): Suggestion[] {
  const q = typed.trim().toLowerCase();
  if (!q) return [];
  // `https://` is the norm and not typed out: `https://gi` asks for the same
  // addresses as `gi`.
  const probe = q.startsWith("https://") ? q.slice("https://".length) : q;
  if (!probe) return [];

  const rankOf = (page: KnownPage): number | null => {
    const url = displayUrl(page.url).toLowerCase();
    const title = page.title.toLowerCase();
    if (url.startsWith(probe)) return 0;
    if (url.includes(probe)) return 1;
    if (title.startsWith(probe)) return 2;
    if (title.includes(probe)) return 3;
    return null;
  };

  const ranked: Array<{ suggestion: Suggestion; rank: number; order: number }> = [];
  const listed = new Set<string>();
  // An address that is bookmarked shows as one, wherever in the list it is
  // matched from.
  const bookmarked = new Set(bookmarks.map((b) => b.url));
  history.concat(bookmarks).forEach((page, order) => {
    const rank = rankOf(page);
    // A page that does not match is skipped without being listed: the same
    // address in the other source may match by its title.
    if (rank === null || listed.has(page.url)) return;
    listed.add(page.url);
    ranked.push({
      suggestion: { kind: bookmarked.has(page.url) ? "bookmark" : "history", ...page },
      rank,
      order,
    });
  });
  return ranked
    .sort((a, b) => a.rank - b.rank || a.order - b.order)
    .slice(0, limit)
    .map((r) => r.suggestion);
}
