import { describe, expect, it } from "vitest";
import recorded from "./fixtures/external-agent-turn.json";
import { agentLabel, agentSessionInput, readyAgents, rememberAgentId, rememberedAgentId, type ExternalAgent } from "./externalAgents";
import type { ProtocolRecord } from "./protocol";
import { createSessionState, markPromptSubmitted, reduceRecord } from "./reducer";
import { saveUpdateRestorePlan } from "./updateContinuity";

const PROMPT = "Read note.txt, then create a file reply.txt containing only the launch code. Then answer in one short sentence.";
const gemini: ExternalAgent = { id: "gemini", name: "Gemini", maker: "Google", state: "ready", signIn: "gemini", website: "geminicli.com" };
const start = () => createSessionState("g", { projectDir: "/work/demo", ...agentSessionInput(gemini) });

describe("external agents", () => {
  // Records written by the Rust translator during a real Gemini session.
  it("shows a real recorded turn as one clean conversation", () => {
    let state = start();
    const approvals: string[] = [];
    for (const record of recorded as unknown as ProtocolRecord[]) {
      if (record.type === "runtime.event" && (record.event as { kind: string }).kind === "prompt_submit") state = markPromptSubmitted(state, PROMPT);
      state = reduceRecord(state, record);
      if (record.type === "approval.required") approvals.push(state.pendingApproval!.prompt);
    }
    expect(state.blocks.filter((block) => block.kind === "user")).toHaveLength(1);
    expect(state.blocks.filter((block) => block.kind === "answer").map((block) => block.final)).toEqual([true]);
    const tools = state.blocks.filter((block) => block.kind === "tool");
    expect(tools.length).toBeGreaterThan(1);
    expect(tools.every((block) => block.status === "completed")).toBe(true);
    expect(approvals).toEqual(["Gemini wants to change /work/demo/reply.txt"]);
    expect(state.outputs.map((output) => output.path)).toEqual(["/work/demo/reply.txt"]);
    expect(state).toMatchObject({ phase: "ready", busy: false, bundle: "Gemini", pendingApproval: undefined, responseIssue: undefined });
    expect(state.agentModels?.models.length).toBe(3);
    expect(state.context.window).toBeGreaterThan(0);
  });

  it("keeps the agent's own refusal through a status update", () => {
    const approval = { ticket_id: "acp-1", prompt: "Gemini wants to change a.txt", options: ["Allow", "Reject"], can_refuse: true };
    const asked = reduceRecord(start(), { type: "approval.required", ...approval } as ProtocolRecord);
    expect(asked.pendingApproval?.canRefuse).toBe(true);
    const polled = reduceRecord(asked, { type: "session.status", state: "awaiting_approval", turn: { active: true }, pending: { approval } } as unknown as ProtocolRecord);
    expect(polled.pendingApproval?.canRefuse).toBe(true);
  });

  it("names the agent, and Amplifier when there is none", () => {
    expect(agentLabel(start())).toBe("Gemini");
    expect(agentLabel(createSessionState("a", { projectDir: "/work" }))).toBe("Amplifier");
    expect(agentSessionInput(undefined)).toEqual({});
  });

  it("offers only agents that can start", () => {
    expect(readyAgents([gemini, { ...gemini, id: "codex", state: "needs-connector" }])).toEqual([gemini]);
  });

  it("remembers the choice and forgets it for Amplifier", () => {
    const values = new Map<string, string>();
    const storage = { getItem: (key: string) => values.get(key) ?? null, setItem: (key: string, value: string) => void values.set(key, value), removeItem: (key: string) => void values.delete(key) };
    rememberAgentId(storage, "gemini");
    expect(rememberedAgentId(storage)).toBe("gemini");
    rememberAgentId(storage, "");
    expect(rememberedAgentId(storage)).toBe("");
  });

  it("does not promise to restore an external session after an update", () => {
    const saved: string[] = [];
    const storage = { getItem: () => null, setItem: (_key: string, value: string) => void saved.push(value), removeItem: () => undefined };
    expect(saveUpdateRestorePlan(storage, [{ ...start(), phase: "ready", runtimeSessionId: "s1" }], "g")).toBe(false);
    expect(saved).toEqual([]);
  });
});
