import { createSignal, For, onMount, Show } from "solid-js";
import type { AiConnection, AiModel } from "../transport";
import { checkSummary } from "./ProviderSetupDialog";

type Result = { state: "checking" | "ok" | "failed"; detail: string };

/** Accounts saved on this computer, each with a free test. */
export function AiConnectionsPanel(props: {
  connections: AiConnection[];
  onRefresh: () => Promise<void>;
  onCheck: (input: { providerType: string }) => Promise<AiModel[]>;
  onConnect: (id?: string) => void;
}) {
  const [results, setResults] = createSignal<Record<string, Result>>({});
  const [error, setError] = createSignal("");
  const record = (id: string, result: Result) => setResults((current) => ({ ...current, [id]: result }));
  const saved = () => props.connections.filter((item) => item.saved);

  onMount(() => void props.onRefresh().catch((reason) => setError(plain(reason))));

  const check = async (connection: AiConnection) => {
    record(connection.id, { state: "checking", detail: "Checking…" });
    try {
      const models = await props.onCheck({ providerType: connection.id });
      record(connection.id, { state: "ok", detail: checkSummary(connection.name, models.length) });
    } catch (reason) {
      record(connection.id, { state: "failed", detail: plain(reason) });
    }
  };

  return (
    <div class="ai-connections">
      <Show when={error()}><div class="dialog-error" role="alert">{error()}</div></Show>
      <div class="agent-list">
        <For each={saved()} fallback={<div class="settings-empty compact">No AI account is connected yet.</div>}>{(connection) => {
          const result = () => results()[connection.id];
          return (
            <article>
              <div>
                <strong>{connection.name}</strong>
                <small role="status" classList={{ failed: result()?.state === "failed" }}>{result()?.detail || "Key saved on this computer"}</small>
              </div>
              <Show when={result()?.state === "ok"}><span class="ready">Works</span></Show>
              <button type="button" class="secondary-button" disabled={result()?.state === "checking"} onClick={() => void check(connection)} aria-label={`Test ${connection.name}`}>Test</button>
              <button type="button" class="secondary-button" onClick={() => props.onConnect(connection.id)} aria-label={`Replace ${connection.name} key`}>Replace key</button>
            </article>
          );
        }}</For>
      </div>
      <div class="settings-form-actions">
        <button type="button" class="primary-button" onClick={() => props.onConnect(props.connections.find((item) => !item.saved)?.id)}>Connect an account</button>
      </div>
    </div>
  );
}

function plain(reason: unknown): string {
  return String(reason).replace(/^Error:\s*/, "");
}
