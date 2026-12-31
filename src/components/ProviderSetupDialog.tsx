import { createMemo, createSignal, For, Show } from "solid-js";
import { keepModalFocus } from "../focusTrap";
import type { AiConnection, AiModel, RuntimeStatus } from "../transport";

interface Props {
  connections: AiConnection[];
  initialProvider?: string;
  onClose: () => void;
  onConfigured: (status: RuntimeStatus) => void;
  check: (input: { providerType: string; apiKey?: string; baseUrl?: string }) => Promise<AiModel[]>;
  configure: (input: {
    providerType: string;
    apiKey: string;
    model?: string;
    baseUrl?: string;
  }) => Promise<RuntimeStatus>;
}

/** Wording of a 401 from `ai_connections.rs`. */
const KEY_REJECTED = "did not accept this key";

const KEY_PAGES: Record<string, string> = {
  anthropic: "platform.claude.com, under API keys",
  openai: "platform.openai.com, under API keys",
  gemini: "aistudio.google.com, under API keys",
  "azure-openai": "your Azure OpenAI resource, under Keys and Endpoint",
  vllm: "whoever runs the server",
};

export function ProviderSetupDialog(props: Props) {
  const [providerType, setProviderType] = createSignal(props.initialProvider || "anthropic");
  const [apiKey, setApiKey] = createSignal("");
  const [model, setModel] = createSignal("");
  const [baseUrl, setBaseUrl] = createSignal("");
  const [busy, setBusy] = createSignal<"check" | "save">();
  const [models, setModels] = createSignal<AiModel[]>();
  const [error, setError] = createSignal<string>();
  const connection = createMemo(() => props.connections.find((item) => item.id === providerType()));
  const name = () => connection()?.name || "Provider";
  const complete = () => Boolean(apiKey().trim() && (!connection()?.needsAddress || baseUrl().trim()));

  // A result belongs to the exact values that were checked.
  const edit = (change: () => void) => {
    change();
    setModels(undefined);
    setModel("");
    setError(undefined);
  };

  const run = async (kind: "check" | "save") => {
    if (busy() || !complete()) return;
    setBusy(kind);
    setError(undefined);
    const input = { providerType: providerType(), apiKey: apiKey(), baseUrl: baseUrl() };
    try {
      if (kind === "check") {
        setModels(await props.check(input));
        return;
      }
      const status = await props.configure({ ...input, model: model() });
      setApiKey("");
      props.onConfigured(status);
      props.onClose();
    } catch (reason) {
      setError(String(reason).replace(/^Error:\s*/, ""));
    } finally {
      setBusy(undefined);
    }
  };

  const submit = (event: SubmitEvent) => {
    event.preventDefault();
    void run(models() ? "save" : "check");
  };

  return (
    <div class="modal-backdrop provider-setup-backdrop" role="presentation" onMouseDown={(event) => event.target === event.currentTarget && !busy() && props.onClose()} onKeyDown={(event) => {
      if (event.key === "Escape" && !busy()) props.onClose();
      else keepModalFocus(event);
    }}>
      <form class="provider-setup-dialog" role="dialog" aria-modal="true" aria-labelledby="provider-setup-title" onSubmit={submit}>
        <div class="dialog-heading">
          <div><div class="eyebrow">AI CONNECTION</div><h2 id="provider-setup-title">Connect an AI account</h2></div>
          <button type="button" class="icon-button" disabled={Boolean(busy())} onClick={props.onClose} aria-label="Close AI connection setup">×</button>
        </div>
        <label>
          Provider
          <select value={providerType()} disabled={Boolean(busy())} onChange={(event) => { const value = event.currentTarget.value; edit(() => { setProviderType(value); setApiKey(""); setBaseUrl(""); }); }}>
            <For each={props.connections}>{(item) => <option value={item.id}>{item.name}</option>}</For>
          </select>
        </label>
        <label>
          API key
          <input type="password" autocomplete="off" spellcheck={false} value={apiKey()} disabled={Boolean(busy())} onInput={(event) => { const value = event.currentTarget.value; edit(() => setApiKey(value)); }} />
          <small>Get one from {KEY_PAGES[providerType()] || "your provider"}. It is saved on this computer only.</small>
        </label>
        <Show when={connection()?.needsAddress} fallback={
          <details class="provider-setup-advanced">
            <summary>Use a different address</summary>
            <AddressField value={baseUrl()} disabled={Boolean(busy())} onChange={(value) => edit(() => setBaseUrl(value))} />
          </details>
        }>
          <AddressField value={baseUrl()} disabled={Boolean(busy())} onChange={(value) => edit(() => setBaseUrl(value))} />
        </Show>
        <Show when={models()}>{(found) => (
          <>
            <p class="provider-setup-result" role="status">{checkSummary(name(), found().length)}</p>
            <label>
              Model
              <Show when={found().length} fallback={<input value={model()} disabled={Boolean(busy())} placeholder={providerType() === "azure-openai" ? "Your deployment name" : "Use the provider's default"} onInput={(event) => setModel(event.currentTarget.value)} />}>
                <select value={model()} disabled={Boolean(busy())} onChange={(event) => setModel(event.currentTarget.value)}>
                  <option value="">Use the provider's default</option>
                  <For each={found()}>{(item) => <option value={item.id}>{item.name === item.id ? item.id : `${item.name} (${item.id})`}</option>}</For>
                </select>
              </Show>
            </label>
          </>
        )}</Show>
        <Show when={connection()?.saved}>
          <p class="provider-setup-note">A {name()} key is already saved. Connecting replaces it for every {name()} connection that uses it.</p>
        </Show>
        <p class="provider-setup-note">New Amplifier sessions will use this connection by default.</p>
        <Show when={error()}><div class="dialog-error" role="alert">{error()}</div></Show>
        <div class="dialog-actions">
          <button type="button" class="secondary-button" disabled={Boolean(busy())} onClick={props.onClose}>Cancel</button>
          <Show when={error() && !models() && !error()!.includes(KEY_REJECTED)}>
            {/* Some gateways serve models without listing them, so only a rejected key is a veto. */}
            <button type="button" class="secondary-button" disabled={Boolean(busy()) || !complete()} onClick={() => void run("save")}>{busy() === "save" ? "Connecting…" : "Connect anyway"}</button>
          </Show>
          <button type="submit" class="primary-button" disabled={Boolean(busy()) || !complete()}>
            {models() ? busy() === "save" ? "Connecting…" : "Connect" : busy() === "check" ? "Checking…" : "Check key"}
          </button>
        </div>
      </form>
    </div>
  );
}

function AddressField(props: { value: string; disabled: boolean; onChange: (value: string) => void }) {
  return (
    <label>
      Address
      <input value={props.value} disabled={props.disabled} placeholder="https://" spellcheck={false} onInput={(event) => props.onChange(event.currentTarget.value)} />
    </label>
  );
}

export function checkSummary(name: string, count: number): string {
  if (!count) return `${name} accepted this key.`;
  return `${name} accepted this key and offers ${count} model${count === 1 ? "" : "s"}.`;
}
