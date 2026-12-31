import type { SessionViewState } from "./protocol";

/** A coding agent Studio can run instead of Amplifier, as reported by the desktop app. */
export interface ExternalAgent {
  id: string;
  name: string;
  maker: string;
  state: "ready" | "needs-connector" | "not-installed";
  signIn: string;
  website: string;
  path?: string | null;
  connector?: string | null;
}

export interface AgentModel {
  id: string;
  name: string;
  description?: string;
}

export const AMPLIFIER = "Amplifier";
const CHOICE_KEY = "amplifier-studio.agent";

/** Who the user is talking to in this session. */
export function agentLabel(state: Pick<SessionViewState, "agentName"> | undefined): string {
  return state?.agentName || AMPLIFIER;
}

export function readyAgents(agents: ExternalAgent[]): ExternalAgent[] {
  return agents.filter((agent) => agent.state === "ready");
}

/** Session fields for a chosen agent; Amplifier needs none. */
export function agentSessionInput(agent: ExternalAgent | undefined): { agentId?: string; agentName?: string } {
  return agent ? { agentId: agent.id, agentName: agent.name } : {};
}

export function rememberedAgentId(storage: Pick<Storage, "getItem">): string {
  return storage.getItem(CHOICE_KEY) || "";
}

export function rememberAgentId(storage: Pick<Storage, "setItem" | "removeItem">, id: string): void {
  if (id) storage.setItem(CHOICE_KEY, id);
  else storage.removeItem(CHOICE_KEY);
}
