// @vitest-environment jsdom
import { act, type ReactElement } from "react";
import { createRoot } from "react-dom/client";
import { describe, expect, it, vi } from "vitest";
import type { SearchResult } from "../types";

const { invoke } = vi.hoisted(() => ({
  invoke: vi.fn(async (command: string) => (command === "find_duplicates" ? [] : "")),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("react-i18next", () => ({
  useTranslation: (ns?: string) => ({
    t: (key: string) => (ns ? `${ns}:${key}` : key),
    i18n: { language: "en" },
  }),
}));
vi.mock("../lib/thumbnails", () => ({ isThumbImage: () => false }));

import { DetailsDialog } from "./DetailsDialog";
import { DuplicatesModal } from "./DuplicatesModal";
import { HelpDialog } from "./HelpDialog";
import { PreviewDialog } from "./PreviewDialog";

const result: SearchResult = {
  path: "/synthetic/notes.md",
  filename: "notes.md",
  snippet: null,
  score: 1,
  file_size: 100,
  modified: 0,
  is_dir: false,
  match_type: "Content",
};

async function render(ui: ReactElement) {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  await act(async () => {
    root.render(ui);
  });
  return {
    host,
    cleanup: () => {
      act(() => root.unmount());
      host.remove();
    },
  };
}

function accessibleName(dialog: Element): string | null {
  const label = dialog.getAttribute("aria-label")?.trim();
  if (label) return label;
  const ids = dialog.getAttribute("aria-labelledby")?.trim().split(/\s+/).filter(Boolean) ?? [];
  const text = ids
    .map((id) => document.getElementById(id)?.textContent?.trim() ?? "")
    .filter(Boolean)
    .join(" ")
    .trim();
  return text || null;
}

function expectModalDialog(host: HTMLElement, name: string) {
  const dialog = host.querySelector('[role="dialog"]');
  expect(dialog).not.toBeNull();
  expect(dialog!.getAttribute("aria-modal")).toBe("true");
  expect(accessibleName(dialog!)).toBe(name);
}

describe("dialog accessibility", () => {
  it("exposes the preview dialog as a named modal", async () => {
    const view = await render(<PreviewDialog result={result} onOpen={() => {}} onClose={() => {}} />);
    try {
      expectModalDialog(view.host, "details:preview.title");
    } finally {
      view.cleanup();
    }
  });

  it("exposes the details dialog as a named modal", async () => {
    const view = await render(<DetailsDialog result={result} onClose={() => {}} />);
    try {
      expectModalDialog(view.host, "details:title");
    } finally {
      view.cleanup();
    }
  });

  it("gives the help dialog the dialog role, modal state and its heading as the name", async () => {
    const view = await render(<HelpDialog onClose={() => {}} />);
    try {
      expectModalDialog(view.host, "help:title");
      const heading = document.getElementById("help-dialog-title");
      expect(heading?.tagName).toBe("H2");
      expect(heading?.textContent).toBe("help:title");
    } finally {
      view.cleanup();
    }
  });

  it("gives the duplicates view the dialog role, modal state and its heading as the name", async () => {
    const view = await render(<DuplicatesModal onClose={() => {}} />);
    try {
      await act(async () => {});
      expect(invoke).toHaveBeenCalledWith("find_duplicates", { maxDistance: 10, limit: 200 });
      expectModalDialog(view.host, "results:duplicates.title");
      const heading = document.getElementById("duplicates-dialog-title");
      expect(heading?.tagName).toBe("H1");
      expect(heading?.textContent).toBe("results:duplicates.title");
    } finally {
      view.cleanup();
    }
  });
});
