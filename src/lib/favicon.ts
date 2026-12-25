// Website icons — where a page's comes from.
//
// A page declares its icon (`<link rel="icon">`) and the backend passes the
// address along in the tab mirror. History and bookmarks know no such
// address: for them the one the site declared when it was last open is
// remembered here (by site), and a site that never declared one is asked for
// the conventional `/favicon.ico`.

/** A declared icon the chrome may load: a web address, or a small inline
 *  image. The backend lets nothing else through (`page_icon`); this is the
 *  same rule, so the chrome never puts an unchecked string into an `<img>`. */
function usableIcon(value: string | null | undefined): string | null {
  if (!value || value.length > 8192) return null;
  if (/^data:image\/[a-z0-9.+-]+;base64,/i.test(value)) return value;
  try {
    const u = new URL(value);
    return u.protocol === "http:" || u.protocol === "https:" ? value : null;
  } catch {
    return null;
  }
}

/** The site a page is on — what an icon is remembered by. "" for a page that
 *  is not on the web. */
function siteOf(pageUrl: string): string {
  try {
    const u = new URL(pageUrl);
    return u.protocol === "http:" || u.protocol === "https:" ? u.origin : "";
  } catch {
    return "";
  }
}

const KEY = "xbr:site-icons";
/** How many sites keep a remembered icon. Past it the slate is wiped: the
 *  sites in use are learned again within a few navigations. */
const MAX_SITES = 500;
let known: Record<string, string> | null = null;

function sites(): Record<string, string> {
  if (!known) {
    try {
      const parsed = JSON.parse(localStorage.getItem(KEY) || "{}") as unknown;
      // `"null"` / `"123"` are valid JSON but not a map: indexing them threw
      // a TypeError during tab events and <Favicon> render.
      known =
        parsed !== null && typeof parsed === "object" && !Array.isArray(parsed)
          ? (parsed as Record<string, string>)
          : {};
    } catch {
      known = {};
    }
  }
  return known;
}

/** The page at `pageUrl` declares `icon` (or, with null, nothing). Remembered
 *  for the site, so its history and bookmark rows can show it too. */
export function rememberIcon(pageUrl: string, icon: string | null | undefined): void {
  const site = siteOf(pageUrl);
  const usable = usableIcon(icon);
  if (!site || !usable) return;
  const map = sites();
  if (map[site] === usable) return;
  const next = Object.keys(map).length >= MAX_SITES ? {} : map;
  next[site] = usable;
  known = next;
  try {
    localStorage.setItem(KEY, JSON.stringify(next));
  } catch {
    // Full or blocked: this run still remembers it.
  }
}

/** The address of the page's icon to load: the one the page declares, else
 *  the one its site declared when it was last open, else the site's
 *  conventional `/favicon.ico`. "" when there is nothing to load (not a page
 *  on the web). */
export function faviconUrl(pageUrl: string, declared?: string | null): string {
  const icon = usableIcon(declared) ?? usableIcon(sites()[siteOf(pageUrl)]);
  if (icon) return icon;
  const site = siteOf(pageUrl);
  return site ? `${site}/favicon.ico` : "";
}
