// @vitest-environment jsdom
import { render } from "solid-js/web";
import { expect, it, vi } from "vitest";
import App from "./App";

vi.stubGlobal("matchMedia", () => ({ matches: true, addEventListener: () => undefined, removeEventListener: () => undefined }));

it("draws the home screen on first launch", () => {
  const root = document.createElement("div"); document.body.append(root);
  const dispose = render(() => <App />, root);
  expect(root.textContent).toContain("What are we building?");
  dispose(); root.remove();
});
