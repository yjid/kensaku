// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

/* Chip counts cover every match, but results arrive one page at a time. A
 * category whose matches all sit past the first page used to show "1" on its
 * chip and then an empty list when clicked, with nothing left on screen to
 * scroll and load the rest. */

const PAGE = 50;
const rows = Array.from({ length: 130 }, (_, i) => {
  const isDir = i === 120; // third page
  const filename = isDir ? "quarterly-folder" : `report-${i}.txt`;
  return {
    path: `/home/u/${filename}`, filename, snippet: null, score: 1, file_size: 1,
    modified: 1, is_dir: isDir, match_type: "FileName",
  };
});
const offsets: number[] = [];
/* Set to make a new search under any other sort fail, keeping the old rows. */
let failOtherSorts = false;
/* Set to keep further pages waiting until the test releases them. */
let pageGate: Promise<void> | null = null;

vi.mock("react-i18next", () => {
  const t = (key: string) => key;
  const i18n = { language: "en", changeLanguage: () => Promise.resolve() };
  return { useTranslation: () => ({ t, i18n }), initReactI18next: { type: "3rdParty", init() {} } };
});
vi.mock("./hooks/useLanguage", () => ({ useLanguage: () => undefined }));
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => undefined) }));
vi.mock("@tauri-apps/api/app", () => ({ getVersion: () => Promise.resolve("1.0.0") }));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (cmd: string, args?: { offset?: number; sort?: string }) => {
    if (cmd === "is_setup_complete") return true;
    if (cmd === "last_query") return "report";
    if (cmd === "search") {
      const offset = args?.offset ?? 0;
      if (failOtherSorts && args?.offset == null && args?.sort !== "best") throw new Error("down");
      offsets.push(offset);
      if (offset > 0 && pageGate) await pageGate;
      return {
        results: rows.slice(offset, offset + PAGE), seq: 0, active_filters: [], hints: [],
        search_time_ms: 1, total: rows.length, mode: "ranked", interpretation: [],
        facets: {
          all: rows.length, types: { doc: rows.length - 1, folder: 1 }, languages: {},
          places: {}, time: {}, size: {}, recent: 0,
        },
      };
    }
    if (cmd === "get_snippets") return [];
    return null;
  },
}));

import App from "./App";

/* One act per step, so each render's effects run before the next wait. */
const settle = async () => {
  for (let i = 0; i < 10; i++) {
    await act(() => new Promise<void>((resolve) => setTimeout(resolve, 20)));
  }
};

describe("category chips", () => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  window.matchMedia ??= (() => ({
    matches: false, addEventListener() {}, removeEventListener() {},
  })) as unknown as typeof window.matchMedia;

  let root: Root;
  let container: HTMLElement;

  beforeEach(async () => {
    offsets.length = 0;
    failOtherSorts = false;
    pageGate = null;
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    act(() => root.render(<App />));
    await settle();
  });

  afterEach(() => {
    act(() => root.unmount());
    document.body.innerHTML = "";
  });

  const chip = (id: string) =>
    [...container.querySelectorAll("button")].find((b) =>
      b.textContent?.startsWith(`categories.${id}`),
    ) as HTMLButtonElement;

  it("loads further pages until the chosen category has something to show", async () => {
    expect(chip("folder").textContent).toBe("categories.folder1");
    expect(container.textContent).not.toContain("quarterly-folder");

    act(() => chip("folder").click());
    await settle();

    expect(offsets).toEqual([0, 50, 100]);
    expect(container.textContent).toContain("quarterly-folder");
  });

  it("does not page through everything for a category without matches", async () => {
    act(() => chip("image").click());
    await settle();

    expect(offsets).toEqual([0]);
    expect(container.textContent).toContain("noResultsNothing");
  });

  it("does not page the old rows after a new sort failed to load", async () => {
    const logged = vi.spyOn(console, "error").mockImplementation(() => undefined);
    failOtherSorts = true;
    act(() => container.querySelector<HTMLElement>('[aria-label="sort.label"]')!.click());
    act(() => container.querySelectorAll<HTMLElement>('[role="option"]')[1].click());
    await settle();
    expect(logged).toHaveBeenCalled();

    act(() => chip("folder").click());
    await settle();
    logged.mockRestore();

    expect(offsets).toEqual([0]);
    expect(container.textContent).toContain("noResultsNothing");
  });

  it.each([
    ["cleared", ""],
    ["replaced by a command", "/"],
  ])("drops a page that arrives after the query was %s", async (_, next) => {
    let release = () => {};
    pageGate = new Promise((resolve) => { release = resolve; });
    act(() => chip("folder").click());
    await settle();
    expect(offsets).toEqual([0, 50]);

    const input = container.querySelector("input")!;
    act(() => {
      // React ignores a value set through its own patched setter.
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, next);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await settle();
    expect(input.value).toBe(next);
    expect(container.textContent).not.toContain("report-");

    release();
    await settle();
    expect(offsets).toEqual([0, 50]);
    expect(container.textContent).not.toContain("report-");
  });
});
