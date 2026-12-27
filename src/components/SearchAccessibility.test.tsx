// @vitest-environment jsdom
import { act, type RefObject } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const rows = Array.from({ length: 130 }, (_, i) => {
  const filename = `report-${i}.txt`;
  return {
    path: `/home/u/${filename}`,
    filename,
    snippet: null,
    score: 1,
    file_size: 1,
    modified: 1,
    is_dir: false,
    match_type: "FileName",
  };
});

let mockedRows = rows;

vi.mock("react-i18next", () => {
  const templates: Record<string, string> = {
    screenReaderResult: "Result {{position}} of {{count}}: {{name}}",
    resultCount: "{{count}} results",
    emptyResults: "No results",
    listboxLabel: "Search results",
  };
  const t = (key: string, opts: Record<string, unknown> = {}) =>
    (templates[key] ?? key).replace(/\{\{(\w+)\}\}/g, (_, name: string) =>
      String(opts[name] ?? ""),
    );
  const i18n = { language: "en", changeLanguage: () => Promise.resolve() };
  return { useTranslation: () => ({ t, i18n }), initReactI18next: { type: "3rdParty", init() {} } };
});
vi.mock("../hooks/useLanguage", () => ({ useLanguage: () => undefined }));
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => undefined) }));
vi.mock("@tauri-apps/api/app", () => ({ getVersion: () => Promise.resolve("1.0.0") }));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (cmd: string, args?: { offset?: number }) => {
    if (cmd === "is_setup_complete") return true;
    if (cmd === "last_query") return "report";
    if (cmd === "search") {
      const offset = args?.offset ?? 0;
      return {
        results: mockedRows.slice(offset, offset + 50),
        seq: 0,
        active_filters: [],
        hints: [],
        search_time_ms: 1,
        total: rows.length,
        mode: "ranked",
        interpretation: [],
        facets: {
          all: rows.length,
          types: { doc: rows.length },
          languages: {},
          places: {},
          time: {},
          size: {},
          recent: 0,
        },
      };
    }
    if (cmd === "get_snippets") return [];
    return null;
  },
}));

import enResults from "../locales/en/results.json";
import enSearch from "../locales/en/search.json";
import ruResults from "../locales/ru/results.json";
import ruSearch from "../locales/ru/search.json";
import zhResults from "../locales/zh/results.json";
import zhSearch from "../locales/zh/search.json";
import App from "../App";
import { FileRow } from "./FileRow";
import { SearchBar } from "./SearchBar";
import { VirtualGrid } from "./VirtualGrid";

const settle = async () => {
  for (let i = 0; i < 10; i++) {
    await act(() => new Promise<void>((resolve) => setTimeout(resolve, 20)));
  }
};

describe("search accessibility", () => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

  beforeEach(() => {
    mockedRows = rows;
    Element.prototype.scrollIntoView = () => undefined;
    vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
    window.matchMedia ??= (() => ({
      matches: false,
      addEventListener() {},
      removeEventListener() {},
    })) as unknown as typeof window.matchMedia;
    document.body.innerHTML = "";
  });

  afterEach(() => {
    document.body.innerHTML = "";
  });

  it("links the combobox to a listbox and announces the selected result", async () => {
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root: Root = createRoot(container);
    act(() => root.render(<App />));
    await settle();

    const input = container.querySelector<HTMLInputElement>('input[role="combobox"]')!;
    expect(input).not.toBeNull();
    expect(input.getAttribute("aria-expanded")).toBe("true");
    expect(input.getAttribute("aria-controls")).toBe("search-results-listbox");

    const listbox = container.querySelector("#search-results-listbox")!;
    expect(listbox.getAttribute("role")).toBe("listbox");
    expect(listbox.getAttribute("aria-label")).toBe("Search results");

    const activeId = input.getAttribute("aria-activedescendant")!;
    expect(activeId).toBe("search-result-option-0");
    const active = document.getElementById(activeId)!;
    expect(active.getAttribute("role")).toBe("option");
    expect(active.getAttribute("aria-selected")).toBe("true");
    expect(active.getAttribute("aria-posinset")).toBe("1");
    expect(active.getAttribute("aria-setsize")).toBe("130");
    expect(active.textContent).toContain("report-0.txt");
    expect(container.querySelector('[role="row"]')).toBeNull();

    const status = container.querySelector<HTMLElement>(
      '[role="status"][aria-live="polite"]',
    )!;
    expect(status.textContent).toBe("Result 1 of 130: report-0.txt");

    input.focus();
    act(() => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
    });
    await settle();

    expect(input.getAttribute("aria-activedescendant")).toBe("search-result-option-1");
    expect(document.activeElement).toBe(input);
    expect(document.getElementById("search-result-option-1")?.getAttribute("aria-selected")).toBe(
      "true",
    );
    expect(status.textContent).toBe("Result 2 of 130: report-1.txt");

    act(() => root.unmount());
  });

  it("announces the filtered count and option positions separately from the visible total", () => {
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    const inputRef = { current: null } as RefObject<HTMLInputElement | null>;
    act(() => {
      root.render(
        <SearchBar
          query="report"
          setQuery={() => undefined}
          inputRef={inputRef}
          onFocusInput={() => undefined}
          resultCount={10}
          total={10}
          listboxId="filtered-listbox"
          listExpanded
          activeOptionId="filtered-option-2"
          activeOptionLabel="report-1.txt"
          activeOptionIndex={1}
          announcementCount={2}
        />,
      );
    });
    const status = container.querySelector<HTMLElement>('[role="status"]')!;
    expect(status.textContent).toBe("Result 2 of 2: report-1.txt");
    expect(container.textContent).toContain("10 results");
    act(() => root.unmount());
  });

  it("announces an empty completed search but stays quiet before results are ready", () => {
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    const inputRef = { current: null } as RefObject<HTMLInputElement | null>;
    act(() => {
      root.render(
        <SearchBar
          query="zzz"
          setQuery={() => undefined}
          inputRef={inputRef}
          onFocusInput={() => undefined}
          resultCount={0}
          total={0}
          listExpanded={false}
          emptyReady
        />,
      );
    });
    expect(container.querySelector('[role="status"]')?.textContent).toBe("No results");
    act(() => {
      root.render(
        <SearchBar
          query="zzz"
          setQuery={() => undefined}
          inputRef={inputRef}
          onFocusInput={() => undefined}
          resultCount={0}
          total={0}
          listExpanded={false}
          emptyReady={false}
        />,
      );
    });
    expect(container.querySelector('[role="status"]')?.textContent).toBe("");
    act(() => root.unmount());
  });

  it("announces an empty search result after the search settles", async () => {
    mockedRows = [];
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    act(() => root.render(<App />));
    await settle();
    const input = container.querySelector<HTMLInputElement>('input[role="combobox"]')!;
    expect(input.getAttribute("aria-expanded")).toBe("false");
    expect(container.querySelector('[role="status"][aria-live="polite"]')?.textContent).toBe(
      "No results",
    );
    act(() => root.unmount());
  });

  it("renders list rows as selectable options", () => {
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    act(() => {
      root.render(
        <FileRow
          id="row-option"
          item={{
            path: "/home/u/report.txt",
            filename: "report.txt",
            file_size: 10,
            modified: 1,
            is_dir: false,
          }}
          query="report"
          selected
          ariaPosInSet={3}
          ariaSetSize={10}
          onSelect={() => undefined}
          onOpen={() => undefined}
        />,
      );
    });
    const row = document.getElementById("row-option")!;
    expect(row.getAttribute("role")).toBe("option");
    expect(row.getAttribute("aria-selected")).toBe("true");
    expect(row.getAttribute("aria-posinset")).toBe("3");
    expect(row.getAttribute("aria-setsize")).toBe("10");
    expect(container.querySelector('[role="row"]')).toBeNull();
    act(() => root.unmount());
  });

  it("defines the accessibility strings in every shipped locale", () => {
    for (const search of [enSearch, zhSearch, ruSearch]) {
      expect(search.screenReaderResult).toContain("{{position}}");
      expect(search.screenReaderResult).toContain("{{count}}");
      expect(search.screenReaderResult).toContain("{{name}}");
    }
    for (const results of [enResults, zhResults, ruResults]) {
      expect(results.listboxLabel.trim().length).toBeGreaterThan(0);
    }
  });

  it("keeps the selected option in the DOM when it is outside the virtual window", () => {
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    const items = Array.from({ length: 130 }, (_, i) => i);
    act(() => {
      root.render(
        <VirtualGrid
          items={items}
          getKey={(item) => String(item)}
          renderItem={(item, index) => (
            <div id={`v-option-${index}`} role="option" aria-selected={item === 120}>
              item {item}
            </div>
          )}
          selectedIndex={120}
          hasMore={false}
          loading={false}
          onNearEnd={() => undefined}
          list
        />,
      );
    });

    expect(container.querySelector('[role="listbox"]')).not.toBeNull();
    const selected = document.getElementById("v-option-120");
    expect(selected).not.toBeNull();
    expect(selected?.getAttribute("role")).toBe("option");
    expect(document.getElementById("v-option-60")).toBeNull();
    const row = selected?.parentElement?.parentElement as HTMLElement;
    const content = row.parentElement as HTMLElement;
    expect(parseFloat(content.style.height)).toBeGreaterThanOrEqual(parseFloat(row.style.top));

    act(() => root.unmount());
  });
});
