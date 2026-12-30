import { describe, expect, it } from "vitest";
import {
  capabilityReadiness,
  capabilitySessionInput,
  capabilityStatusLabel,
  sessionUsesCapability,
  STUDIO_CAPABILITIES,
} from "./capabilities";

describe("Studio capabilities", () => {
  it("launches the active fast-decisions bundle while preserving the selected main provider and model", () => {
    const capability = STUDIO_CAPABILITIES.find((item) => item.id === "fast-decisions")!;
    const input = capabilitySessionInput(capability, "/work/project", { model: "qwen-main", provider: "vllm-local" });
    expect(input).toMatchObject({
      projectDir: "/work/project", model: "qwen-main", provider: "vllm-local",
      capabilityId: "fast-decisions", mode: "auto",
    });
    expect(input.bundle).toMatch(/amplifier-bundle-fast-decisions@[0-9a-f]{40}#subdirectory=bundles\/active\.yaml$/);
    expect(capabilityReadiness(capability, { bundles: [], providers: [] })).toBe("on-demand");
    expect(sessionUsesCapability(capability, { bundle: input.bundle! })).toBe(true);
    expect(sessionUsesCapability(capability, { bundle: "tui" })).toBe(false);
  });

  it("pins the image studio and Attractor", () => {
    const imagen = STUDIO_CAPABILITIES.find((item) => item.id === "imagen")!;
    expect(imagen.bundle).toContain("@v2.0.0");
    expect(capabilitySessionInput(imagen, "/tmp/project")).toMatchObject({
      projectDir: "/tmp/project",
      bundle: imagen.bundle,
      mode: "auto",
      capabilityId: "imagen",
    });
    const attractor = STUDIO_CAPABILITIES.find((item) => item.id === "attractor")!;
    expect(attractor.bundle).toMatch(
      /^git\+https:\/\/github\.com\/microsoft\/amplifier-bundle-attractor@[0-9a-f]{40}#subdirectory=bundles\/attractor-interactive\.yaml$/,
    );
    expect(capabilityReadiness(attractor, { bundles: [], providers: [] })).toBe("on-demand");
    expect(attractor.requirements.join(" ")).toContain("typed pipeline event contract");
  });

  it("does not claim an on-demand bundle is installed", () => {
    const imagen = STUDIO_CAPABILITIES.find((item) => item.id === "imagen")!;
    expect(capabilityReadiness(imagen, { bundles: [], providers: [] })).toBe("on-demand");
    expect(capabilityReadiness(imagen, {
      bundles: [{ name: "imagen", active: false, location: "cache", status: "available" }],
      providers: [],
    })).toBe("catalogued");
    expect(capabilityStatusLabel("on-demand")).toBe("Downloads when you start");
  });

  it("distinguishes a capability mounted in this tab from one available in Studio", () => {
    const imagen = STUDIO_CAPABILITIES.find((item) => item.id === "imagen")!;
    expect(sessionUsesCapability(imagen, { bundle: "tui", capabilityId: undefined })).toBe(false);
    expect(sessionUsesCapability(imagen, { bundle: "imagen", capabilityId: undefined })).toBe(true);
    expect(sessionUsesCapability(imagen, { bundle: "tui", capabilityId: "imagen" })).toBe(true);
  });
});

it("offers smart tools as host-checked workflows rather than installed bundles", () => {
  for (const id of ["tmux-fleet", "digital-twin"]) {
    const capability = STUDIO_CAPABILITIES.find((item) => item.id === id)!;
    expect(capabilityReadiness(capability, { bundles: [], providers: [] })).toBe("host-check");
    expect(capability.bundle).toBeUndefined();
    expect(capability.initialPrompt).toContain("compute host");
    expect(capability.initialPrompt).toContain("--confirmed");
  }
});

it("offers one Reach capability for browser and computer work", () => {
  const ids = STUDIO_CAPABILITIES.map((item) => item.id);
  expect(ids).toEqual(["reach", "fast-decisions", "tmux-fleet", "digital-twin", "imagen", "attractor"]);
  const reach = STUDIO_CAPABILITIES.find((item) => item.id === "reach")!;
  expect(capabilityReadiness(reach, { bundles: [], providers: [] })).toBe("host-check");
  expect(reach.bundle).toBeUndefined();
  expect(reach.initialPrompt).toContain("--local call system.info");
  expect(reach.initialPrompt).toContain("do not install automatically");
});
