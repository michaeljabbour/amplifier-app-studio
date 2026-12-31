import { For, Show } from "solid-js";
import { laneLivePreview, liveAgentCount, orderAgentLanes } from "../agentLanes";
import type { LaneState, SessionViewState } from "../protocol";
import { groupByDirectory } from "../sessionGroups";
import { Markdown } from "./Markdown";
import { ExecutionPresence } from "./ExecutionMap";

interface Props {
  state: SessionViewState;
  parallelSummary: string;
  sessions?: SessionViewState[];
  onSelectSession?: (id: string) => void;
  onLoop?: () => void;
  lanes: LaneState[];
  selectedLaneId?: string;
  onSelectLane: (id: string) => void;
  onNew: () => void;
  onResume: () => void;
}

export function WorkspaceSidebar(props: Props) {
  const projectName = () => props.state.projectDir.split(/[\\/]/).filter(Boolean).at(-1) || "No project";
  const orderedLanes = () => orderAgentLanes(props.lanes);
  const activeLanes = () => orderedLanes().filter((lane) => lane.status === "running" || lane.status === "attention");
  const historicalLanes = () => orderedLanes().filter((lane) => lane.status === "completed" || lane.status === "detached");
  const liveCount = () => liveAgentCount(props.lanes);

  return (
    <aside class="workbench-sidebar" aria-label="Workspace navigation">
      <div class="sidebar-project">
        <div class="section-kicker">WORKSPACE</div>
        <strong>{projectName()}</strong>
        <span title={props.state.projectDir}>{props.state.projectDir || "Choose a project to begin"}</span>
      </div>

      <section class="sidebar-section">
        <div class="sidebar-session-actions">
          <button class="primary" onClick={props.onNew}>+ New session</button>
          <button onClick={props.onResume}>History</button>
        </div>
        <ExecutionPresence state={props.state} onOpen={() => props.onLoop?.()} />
      </section>
      <nav class="sidebar-projects" aria-label="Sessions by directory">
        <For each={groupByDirectory(props.sessions || [props.state], (session) => ({ path: session.projectDir, host: session.hostId, hostName: session.hostName }))}>{(group) => (
          <details open class="directory-group">
            <summary title={`${group.hostName} · ${group.path}`}>▱ {group.name}<span>{group.items.length}</span></summary>
            <For each={group.items}>{(session) => <button class="sidebar-session" classList={{ selected: session.guiId === props.state.guiId }} onClick={() => props.onSelectSession?.(session.guiId)} title={session.title}>
              <span class={`tab-status phase-${session.phase}`} /><span>{session.title}</span>
            </button>}</For>
          </details>
        )}</For>
      </nav>
      <Show when={props.lanes.length > 0 || props.state.phase === "degraded" || props.state.busy}>
      <section class="sidebar-section agents-section">
        <div class="sidebar-heading">
          <span>THIS SESSION'S AGENTS</span>
          <b classList={{ live: liveCount() > 0 }}>{liveCount() > 0 ? `${liveCount()} LIVE · ${props.lanes.length} TOTAL` : `${props.lanes.length} TOTAL`}</b>
        </div>
        <Show
          when={props.lanes.length > 0}
          fallback={
            <div class="agent-empty">
              <strong>{props.state.phase === "degraded"
                ? "Agent history is incomplete"
                : props.state.restoreProgress && props.state.phase === "starting"
                ? "Restoring agent history"
                : props.state.busy
                  ? props.state.agentName ? `${props.state.agentName} is working` : "Coordinator is working"
                  : "No child agents this turn"}</strong>
              <p>{props.state.phase === "degraded"
                ? "Retry the restore or open the partial session. Missing completions will be marked as detached."
                : props.state.restoreProgress && props.state.phase === "starting"
                ? "Historical and active child workspaces will appear after the session status is reconciled."
                : props.state.busy
                  ? props.state.agentName ? "Its steps appear in the conversation." : "If this session creates specialists, each child workspace will appear here live."
                  : "Child agents belong to the active session; top tabs are separate parallel runtimes."}</p>
            </div>
          }
        >
          <div class="agent-workspaces">
            <For each={activeLanes()}>{(lane) => <AgentWorkspaceButton
              lane={lane}
              selected={lane.id === props.selectedLaneId}
              onSelect={() => props.onSelectLane(lane.id)}
            />}</For>
            <Show when={historicalLanes().length > 0}>
              <div class="agent-history-label"><span>RECORDED AGENT HISTORY</span><b>{historicalLanes().length}</b></div>
            </Show>
            <For each={historicalLanes()}>{(lane) => <AgentWorkspaceButton
              lane={lane}
              selected={lane.id === props.selectedLaneId}
              onSelect={() => props.onSelectLane(lane.id)}
            />}</For>
          </div>
        </Show>
      </section>
      </Show>
    </aside>
  );
}

function AgentWorkspaceButton(props: { lane: LaneState; selected: boolean; onSelect: () => void }) {
  const runningTools = () => props.lane.tools.filter((tool) => tool.status === "running").length;
  const livePreview = () => props.lane.status === "running" ? laneLivePreview(props.lane) : undefined;
  return (
    <button
      class={`agent-workspace ${props.lane.status}`}
      classList={{ selected: props.selected }}
      onClick={props.onSelect}
      aria-label={`Inspect ${props.lane.agent}, ${props.lane.status}, ${props.lane.activity}`}
    >
      <span class="agent-status-word">{props.lane.status === "running" ? "LIVE" : props.lane.status === "completed" ? "DONE" : props.lane.status === "detached" ? "UNKNOWN" : "CHECK"}</span>
      <span class="agent-workspace-copy">
        <strong>{props.lane.agent}</strong>
        <Markdown compact class="agent-summary" text={props.lane.activity} />
        <Show when={livePreview()} keyed>{(preview) => (
          <div class={`agent-live-preview ${preview.kind}`}>
            <span>{preview.kind === "thinking" ? "THINKING" : "REPORTING"}</span>
            <Markdown compact text={preview.text} />
          </div>
        )}</Show>
        <Show when={runningTools() > 0}><em>{runningTools()} operation{runningTools() === 1 ? "" : "s"} running</em></Show>
      </span>
      <span class="agent-open-label">Open</span>
    </button>
  );
}
