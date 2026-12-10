import { beforeEach, describe, expect, it, vi } from "vitest";

type Icons = typeof import("./favicon");

/** The module keeps what it learned between calls (and in localStorage):
 *  every test starts without it. */
let icons: Icons;
beforeEach(async () => {
  localStorage.clear();
  vi.resetModules();
  icons = await import("./favicon");
});

describe("website icons", () => {
  it("takes the one the page declares, else the site's conventional one", () => {
    expect(icons.faviconUrl("https://a.example/x", "https://cdn.example/a.png")).toBe(
      "https://cdn.example/a.png",
    );
    expect(icons.faviconUrl("https://a.example/x")).toBe("https://a.example/favicon.ico");
    expect(icons.faviconUrl("http://localhost:8080/x")).toBe("http://localhost:8080/favicon.ico");
    // Not a page on the web: nothing to load.
    expect(icons.faviconUrl("about:blank")).toBe("");
    expect(icons.faviconUrl("file:///C:/a.html")).toBe("");
    expect(icons.faviconUrl("")).toBe("");
  });

  it("loads only what the backend lets through", () => {
    for (const bad of [
      "file:///C:/x.png",
      "javascript:alert(1)",
      "asset://localhost/x.png",
      "data:text/html;base64,PGI+",
      "data:image/svg+xml,<svg/>",
    ]) {
      expect(icons.faviconUrl("https://a.example/", bad), bad).toBe(
        "https://a.example/favicon.ico",
      );
    }
    // The small inline image many sites ship.
    const inline = "data:image/svg+xml;base64,PHN2Zy8+";
    expect(icons.faviconUrl("https://a.example/", inline)).toBe(inline);
  });

  it("remembers a site's icon for the rows that know no address", () => {
    icons.rememberIcon("https://a.example/page/1", "https://cdn.example/a.png");
    // A history row of the same site.
    expect(icons.faviconUrl("https://a.example/page/2")).toBe("https://cdn.example/a.png");
    // Another site is untouched.
    expect(icons.faviconUrl("https://b.example/")).toBe("https://b.example/favicon.ico");
    // What the page declares itself still wins.
    expect(icons.faviconUrl("https://a.example/x", "https://a.example/other.ico")).toBe(
      "https://a.example/other.ico",
    );
  });

  it("learns nothing from what may not be loaded, nor from a page not on the web", () => {
    icons.rememberIcon("https://a.example/", "file:///C:/x.png");
    icons.rememberIcon("about:blank", "https://a.example/x.png");
    // A page that declares none does not unlearn the site's.
    icons.rememberIcon("https://b.example/", null);
    expect(icons.faviconUrl("https://a.example/")).toBe("https://a.example/favicon.ico");
    expect(icons.faviconUrl("https://b.example/")).toBe("https://b.example/favicon.ico");
  });
});
