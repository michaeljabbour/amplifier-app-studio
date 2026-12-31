import { For, Show } from "solid-js";
import type { ExternalAgent } from "../externalAgents";

const STATE_LABELS: Record<ExternalAgent["state"], string> = {
  ready: "Ready",
  "needs-connector": "Needs connector",
  "not-installed": "Not installed",
};

export function AgentsSection(props: {
  agents: ExternalAgent[];
  available: boolean;
  loading: boolean;
  installingId: string;
  onInstall: (id: string) => void;
  onRefresh: () => void;
}) {
  return (
    <div class="settings-section">
      <div class="settings-section-heading">
        <div class="eyebrow">AGENTS</div>
        <h3>Other agents</h3>
        <p>Studio can run agents already installed on this computer. Choose one when you start a session.</p>
      </div>
      <Show when={props.available} fallback={<div class="settings-empty">Other agents run only in the Studio desktop app.</div>}>
        <div class="agent-list">
          <For each={props.agents} fallback={<div class="settings-empty compact" role="status">{props.loading ? "Looking for agents…" : "No agents to show."}</div>}>{(agent) => (
            <article>
              <div>
                <strong>{agent.name}</strong>
                <small>{agentDetail(agent)}</small>
              </div>
              <span classList={{ ready: agent.state === "ready" }}>{STATE_LABELS[agent.state]}</span>
              <Show when={agent.state === "needs-connector"}>
                <button type="button" class="secondary-button" disabled={Boolean(props.installingId)} onClick={() => props.onInstall(agent.id)}>
                  {props.installingId === agent.id ? "Installing…" : "Install connector"}
                </button>
              </Show>
            </article>
          )}</For>
        </div>
        <div class="settings-callout">
          <strong>What to expect</strong>
          <p>Each agent uses its own account and bills to it. Each also follows its own permission rules, so some change files without asking. Studio shows a request whenever the agent asks.</p>
          <p>Studio does not save or reopen these conversations yet. Files the agent changes stay in your project folder.</p>
        </div>
        <div class="settings-form-actions">
          <button type="button" class="secondary-button" disabled={props.loading || Boolean(props.installingId)} onClick={props.onRefresh}>{props.loading ? "Checking…" : "Check again"}</button>
        </div>
      </Show>
    </div>
  );
}

export function agentDetail(agent: ExternalAgent): string {
  if (agent.state === "not-installed") return `Get it from ${agent.website}, then check again.`;
  if (agent.state === "needs-connector") return `Installed. The connector is a small download from npm: ${agent.connector}`;
  return `If it asks you to sign in, run in Terminal: ${agent.signIn}`;
}
