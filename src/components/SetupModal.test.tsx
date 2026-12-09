// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it, vi } from "vitest";

const { invoke, windowApi } = vi.hoisted(() => ({
  invoke: vi.fn((command: string) => {
    if (command === "get_suggested_directories") return Promise.resolve([]);
    if (command === "is_setup_configured") return Promise.resolve(false);
    if (command === "get_config") return Promise.resolve({ watched_dirs: [] });
    return Promise.resolve({});
  }),
  windowApi: {
    setSkipTaskbar: vi.fn().mockResolvedValue(undefined),
    setAlwaysOnTop: vi.fn().mockResolvedValue(undefined),
    setDecorations: vi.fn().mockResolvedValue(undefined),
  },
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => windowApi }));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key }),
  Trans: () => null,
}));
vi.mock("../hooks/useTheme", () => ({ useTheme: () => ({ theme: "dark", toggle: vi.fn() }) }));

import { SetupModal } from "./SetupModal";

it("shows setup in the Dock while mounted and restores the selected mode on exit", async () => {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);

  await act(async () => {
    root.render(<SetupModal onSetupCompleted={() => {}} />);
  });
  expect(invoke).toHaveBeenCalledWith("apply_setup_window_mode");

  await act(async () => root.unmount());
  expect(invoke).toHaveBeenCalledWith("apply_window_mode");
  container.remove();
});
