import { describe, expect, it } from "vitest";
import { completeAddress, displayUrl, rowForEnter, splitAddress, suggest } from "./omnibox";

describe("address bar text", () => {
  it("suggests addresses without the https:// that is the norm", () => {
    expect(displayUrl("https://www.youtube.com/watch?v=1")).toBe("www.youtube.com/watch?v=1");
    expect(displayUrl("HTTPS://example.com/")).toBe("example.com/");
    // Insecure addresses keep their scheme: they should not pass for secure ones.
    expect(displayUrl("http://example.com/")).toBe("http://example.com/");
    expect(displayUrl("about:blank")).toBe("about:blank");
  });

  it("grows what was typed into the most recent address that starts with it", () => {
    const history = [
      "zhihu.com/question/9",
      "github.com/tauri-apps/tauri",
      "github.com",
      "www.bilibili.com",
    ];
    // Case does not matter, and the most recent match wins.
    expect(completeAddress("gi", history)).toBe("github.com/tauri-apps/tauri");
    expect(completeAddress("GitHub", history)).toBe("github.com/tauri-apps/tauri");
    expect(completeAddress("zhihu.com", history)).toBe("zhihu.com/question/9");
    expect(completeAddress("www.bilibili", history)).toBe("www.bilibili.com");
    // Surrounding space is the user's, not part of the address.
    expect(completeAddress("  gi ", history)).toBe("github.com/tauri-apps/tauri");
  });

  it("never completes what is on its way to being a search — or an address that is already whole", () => {
    const history = ["github.com", "github.com/tauri-apps/tauri", "www.baidu.com/s?wd=a+b"];
    // A single character, a query with a space.
    expect(completeAddress("g", history)).toBeNull();
    expect(completeAddress("github commits", history)).toBeNull();
    expect(completeAddress("   ", history)).toBeNull();
    // Typed in full: `github.com` means github.com, not whichever longer
    // page was visited more recently.
    expect(completeAddress("github.com", history)).toBeNull();
    // Nothing in history starts with it.
    expect(completeAddress("zzz", history)).toBeNull();
    expect(completeAddress("git", [])).toBeNull();
  });

  it("knows an address typed in full even when the history keeps its slash", () => {
    // What the history really holds: a site's front page as the page reported
    // it, `github.com/`, slash and all — which nobody types. Typed in full it
    // used to pass as "not in the history" and grow into whichever longer
    // page was visited more recently (Enter went there too).
    const history = ["github.com/tauri-apps/tauri", "github.com/", "news.ycombinator.com/"];
    expect(completeAddress("github.com", history)).toBeNull();
    expect(completeAddress("GitHub.com/", history)).toBeNull();
    // …while a host still being typed is completed as before.
    expect(completeAddress("github.co", history)).toBe("github.com/tauri-apps/tauri");
    expect(completeAddress("news.ycombinator", history)).toBe("news.ycombinator.com/");
  });

  it("completes an explicitly typed https:// and keeps it in the result", () => {
    const history = ["github.com/tauri-apps/tauri"];
    expect(completeAddress("https://gi", history)).toBe("https://github.com/tauri-apps/tauri");
    expect(completeAddress("https://", history)).toBeNull();
    // `http://` is not stripped from history, so it is matched as typed — and
    // a secure address is never offered for an insecure prefix.
    expect(completeAddress("http://gi", history)).toBeNull();
    // Other schemes are not addresses this completes.
    expect(completeAddress("ftp://gi", history)).toBeNull();
  });

  it("splits a web address into the site and the rest, and says whether it is https", () => {
    expect(splitAddress("https://example.com:8443/a/b?q=1#top")).toEqual({
      scheme: "https",
      host: "example.com:8443",
      rest: "/a/b?q=1#top",
      secure: true,
    });
    expect(splitAddress("http://example.com/")).toEqual({
      scheme: "http",
      host: "example.com",
      rest: "/",
      secure: false,
    });
  });

  it("has nothing to emphasize in a page without a site", () => {
    expect(splitAddress("about:blank")).toBeNull();
    expect(splitAddress("file:///C:/Users/u/a.html")).toBeNull();
    expect(splitAddress("not a url")).toBeNull();
  });
});

describe("address bar dropdown", () => {
  // Most recent first, the way the history is listed.
  const history = [
    { url: "https://github.com/tauri-apps/tauri", title: "GitHub - tauri-apps/tauri" },
    { url: "https://news.ycombinator.com/", title: "Hacker News" },
    { url: "https://github.com/", title: "GitHub" },
    { url: "https://docs.python.org/3/", title: "Python docs" },
  ];
  const bookmarks = [
    { url: "https://github.com/tauri-apps/tauri", title: "Tauri" },
    { url: "https://developer.mozilla.org/", title: "MDN Web Docs" },
  ];

  it("lists nothing for nothing typed", () => {
    expect(suggest("", history, bookmarks)).toEqual([]);
    expect(suggest("   ", history, bookmarks)).toEqual([]);
    // Only the scheme of the norm.
    expect(suggest("https://", history, bookmarks)).toEqual([]);
  });

  it("lists an address that starts with the text before one that contains it", () => {
    expect(suggest("git", history, bookmarks).map((s) => s.url)).toEqual([
      "https://github.com/tauri-apps/tauri",
      "https://github.com/",
    ]);
    // `https://` is the norm and is not typed out.
    expect(suggest("HTTPS://git", history, bookmarks).map((s) => s.url)).toEqual([
      "https://github.com/tauri-apps/tauri",
      "https://github.com/",
    ]);
  });

  it("agrees with the inline completion on where the first row goes", () => {
    const addresses = history.map((h) => displayUrl(h.url));
    for (const typed of ["gi", "GitHub", "docs.py"]) {
      const first = suggest(typed, history, bookmarks)[0];
      expect(first && displayUrl(first.url), typed).toBe(completeAddress(typed, addresses));
    }
  });

  it("lets Enter take the first row only where that row IS the completion", () => {
    const addresses = history.map((h) => displayUrl(h.url));
    // An address on its way to being typed: the first row is the completion.
    expect(rowForEnter("gi", suggest("gi", history, bookmarks), addresses)).toBe(0);
    expect(
      rowForEnter("HTTPS://git", suggest("HTTPS://git", history, bookmarks), addresses),
    ).toBe(0);
    // Nothing is completed — a match by title, a single character, a query
    // with a space — so Enter takes the typed text. (The first row used to be
    // taken regardless: Enter then opened a history page instead of running
    // the search the user had typed.)
    expect(rowForEnter("hacker", suggest("hacker", history, bookmarks), addresses)).toBe(-1);
    expect(rowForEnter("g", suggest("g", history, bookmarks), addresses)).toBe(-1);
    expect(rowForEnter("git tauri", suggest("git tauri", history, bookmarks), addresses)).toBe(-1);
    // Only a bookmark's address starts with it: listed first, still no completion.
    expect(rowForEnter("devel", suggest("devel", history, bookmarks), addresses)).toBe(-1);
    // Typed in full — an address the history knows, slash or no slash — means
    // that address, not whichever longer page is listed with it.
    expect(
      rowForEnter(
        "docs.python.org/3/",
        suggest("docs.python.org/3/", history, bookmarks),
        addresses,
      ),
    ).toBe(-1);
    expect(
      rowForEnter("github.com", suggest("github.com", history, bookmarks), addresses),
    ).toBe(-1);
    // Nothing listed at all.
    expect(rowForEnter("zzz", suggest("zzz", history, bookmarks), addresses)).toBe(-1);
    expect(rowForEnter("", [], addresses)).toBe(-1);
  });

  it("finds a page by its title too — the address need not contain the text", () => {
    // An address that starts with the text outranks a title that contains
    // it, wherever that title is.
    expect(suggest("doc", history, bookmarks).map((s) => s.url)).toEqual([
      "https://docs.python.org/3/",
      "https://developer.mozilla.org/",
    ]);
    // "News" is only in a title.
    expect(suggest("news", history, bookmarks).map((s) => s.url)).toEqual([
      "https://news.ycombinator.com/",
    ]);
    // A page nobody knows about.
    expect(suggest("zzz", history, bookmarks)).toEqual([]);
  });

  it("shows a bookmarked address as a bookmark, and lists it once", () => {
    // …/tauri is in the history and in the bookmarks: one row, with the star
    // and the title the history knows.
    expect(suggest("tauri", history, bookmarks)).toEqual([
      {
        kind: "bookmark",
        url: "https://github.com/tauri-apps/tauri",
        title: "GitHub - tauri-apps/tauri",
      },
    ]);
    // A bookmark found by its own title alone.
    expect(suggest("mdn", history, bookmarks)).toEqual([
      { kind: "bookmark", url: "https://developer.mozilla.org/", title: "MDN Web Docs" },
    ]);
    // The history entry of an address does not match, its bookmark does.
    expect(
      suggest("web", [{ url: "https://a.example/", title: "A" }], [{ url: "https://a.example/", title: "Web A" }]),
    ).toEqual([{ kind: "bookmark", url: "https://a.example/", title: "Web A" }]);
    // "Python docs" is history only.
    expect(suggest("python", history, bookmarks)[0].kind).toBe("history");
  });

  it("lists no more than it has room for", () => {
    const many = Array.from({ length: 20 }, (_, i) => ({
      url: `https://s${i}.example/`,
      title: "",
    }));
    expect(suggest("s", many, [])).toHaveLength(8);
    expect(suggest("s", many, [], 3)).toHaveLength(3);
  });
});
