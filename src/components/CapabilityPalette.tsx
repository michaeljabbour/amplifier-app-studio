import { For, Show } from "solid-js";
import {
  capabilityReadiness,
  capabilityStatusLabel,
  STUDIO_CAPABILITIES,
  type StudioCapability,
} from "../capabilities";
import type { CapabilityCatalog } from "../protocol";

interface Props {
  catalog: CapabilityCatalog;
  catalogError?: string;
  onClose: () => void;
  onLaunch: (capability: StudioCapability) => void;
}

export function CapabilityPalette(props: Props) {
  return (
    <div class="modal-backdrop capability-backdrop" onMouseDown={(event) => event.target === event.currentTarget && props.onClose()}>
      <section class="capability-palette" aria-label="Session capabilities">
        <header class="capability-heading">
          <div>
            <h2>Add a capability</h2>
            <p>Each one opens in its own session, so your current work keeps going.</p>
          </div>
          <button type="button" class="icon-button" aria-label="Close capabilities" onClick={props.onClose}>×</button>
        </header>

        <Show when={props.catalogError} keyed>{(message) => (
          <div class="catalog-discovery-warning" role="status">
            Studio could not check what is installed: {message.replace(/\.+$/, "")}. You can still start any of these.
          </div>
        )}</Show>

        <div class="capability-grid">
          <For each={STUDIO_CAPABILITIES}>{(capability) => {
            const readiness = capabilityReadiness(capability, props.catalog);
            return (
              <article class={`capability-card ${capability.accent}`}>
                <div class="capability-card-top">
                  <span>{capability.eyebrow}</span>
                  <small>{capabilityStatusLabel(readiness)}</small>
                </div>
                <h3>{capability.name}</h3>
                <strong>{capability.outcome}</strong>
                <details class="capability-details">
                  <summary>What it needs</summary>
                  <p>{capability.description}</p>
                  <ul class="capability-requirements">
                    <For each={capability.requirements}>{(requirement) => <li>{requirement}</li>}</For>
                  </ul>
                </details>
                <footer>
                  <button type="button" class="secondary-button" onClick={() => props.onLaunch(capability)}>{capability.action}</button>
                </footer>
              </article>
            );
          }}</For>
        </div>
      </section>
    </div>
  );
}
