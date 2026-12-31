// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import { RUNTIME_SETTINGS_SECTIONS } from "../settingsSchema";
import { SETTINGS_GROUPS, settingsGroupsMatching } from "./StudioSettingsDialog";

const ids = (groups: typeof SETTINGS_GROUPS) => groups.flatMap((group) => group.items.map((item) => item.id));

describe("settings navigation", () => {
  it("lists every runtime section exactly once", () => {
    const listed = ids(SETTINGS_GROUPS);
    expect(new Set(listed).size).toBe(listed.length);
    expect([...listed].sort()).toEqual([...RUNTIME_SETTINGS_SECTIONS.map((item) => item.id), "agents", "appearance", "connection", "maintenance"].sort());
  });

  it("searches settings in every section", () => {
    expect(ids(settingsGroupsMatching("gemini"))).toEqual(["providers", "agents"]);
    expect(ids(settingsGroupsMatching("  Compaction "))).toEqual(["behavior"]);
    expect(settingsGroupsMatching("no such setting")).toEqual([]);
    expect(settingsGroupsMatching("")).toBe(SETTINGS_GROUPS);
  });
});
