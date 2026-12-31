// @vitest-environment jsdom
import { render } from "solid-js/web";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { AiConnection, AiModel, RuntimeStatus } from "../transport";
import { AiConnectionsPanel } from "./AiConnectionsPanel";
import { ProviderSetupDialog } from "./ProviderSetupDialog";

const connections: AiConnection[] = [
  { id: "anthropic", name: "Anthropic", saved: true, needsAddress: false },
  { id: "vllm", name: "OpenAI-compatible server", saved: false, needsAddress: true },
];
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); document.body.replaceChildren(); });

const button = (label: string) => [...document.querySelectorAll("button")].find((item) => item.textContent === label);
const type = (input: HTMLInputElement, value: string) => { input.value = value; input.dispatchEvent(new InputEvent("input", { bubbles: true })); };
const settle = () => new Promise((resolve) => setTimeout(resolve));

function open(check: (input: { providerType: string }) => Promise<AiModel[]>, initialProvider = "anthropic") {
  const configure = vi.fn(async () => ({}) as RuntimeStatus);
  const root = document.body.appendChild(document.createElement("div"));
  dispose = render(() => <ProviderSetupDialog connections={connections} initialProvider={initialProvider} check={check} configure={configure} onClose={() => {}} onConfigured={() => {}} />, root);
  return configure;
}

describe("connecting an AI account", () => {
  it("checks the key before saving, then saves the chosen model", async () => {
    const configure = open(async () => [{ id: "claude-x", name: "Claude X" }]);
    expect(document.body.textContent).toContain("Connecting replaces it");
    type(document.querySelector<HTMLInputElement>("input[type=password]")!, "sk-test");
    button("Check key")!.click();
    await settle();
    expect(configure).not.toHaveBeenCalled();
    expect(document.querySelector("[role=status]")!.textContent).toBe("Anthropic accepted this key and offers 1 model.");
    const model = [...document.querySelectorAll("select")].at(-1)!;
    model.value = "claude-x";
    model.dispatchEvent(new Event("change", { bubbles: true }));
    button("Connect")!.click();
    await settle();
    expect(configure).toHaveBeenCalledWith(expect.objectContaining({ providerType: "anthropic", apiKey: "sk-test", model: "claude-x" }));
  });

  it("requires another check after the key changes", async () => {
    open(async () => [{ id: "claude-x", name: "Claude X" }]);
    const key = document.querySelector<HTMLInputElement>("input[type=password]")!;
    type(key, "sk-one");
    button("Check key")!.click();
    await settle();
    expect(button("Connect")).toBeTruthy();
    type(key, "sk-two");
    expect(button("Connect")).toBeUndefined();
    expect(button("Check key")).toBeTruthy();
  });

  it("explains a refusal, and needs an address for your own server", async () => {
    let reason = "The server did not accept this key";
    open(async () => { throw new Error(reason); }, "vllm");
    type(document.querySelector<HTMLInputElement>("input[type=password]")!, "sk-test");
    expect(button("Check key")!.disabled).toBe(true);
    type(document.querySelector<HTMLInputElement>("input[placeholder='https://']")!, "http://localhost:8000/v1");
    button("Check key")!.click();
    await settle();
    expect(document.querySelector("[role=alert]")!.textContent).toBe("The server did not accept this key");
    expect(button("Connect anyway")).toBeUndefined();
    reason = "The server has no model list at this address";
    button("Check key")!.click();
    await settle();
    expect(button("Connect anyway")).toBeTruthy();
  });
});

describe("saved AI accounts", () => {
  it("lists only saved accounts and tests one on request", async () => {
    const root = document.body.appendChild(document.createElement("div"));
    const check = vi.fn(async () => [{ id: "a", name: "A" }, { id: "b", name: "B" }]);
    const refresh = vi.fn(async () => {});
    dispose = render(() => <AiConnectionsPanel connections={connections} onRefresh={refresh} onCheck={check} onConnect={() => {}} />, root);
    expect(document.querySelectorAll("article")).toHaveLength(1);
    expect(check).not.toHaveBeenCalled();
    button("Test")!.click();
    await settle();
    expect(check).toHaveBeenCalledWith({ providerType: "anthropic" });
    expect(root.textContent).toContain("offers 2 models");
    expect(refresh).toHaveBeenCalledTimes(1);
  });
});
