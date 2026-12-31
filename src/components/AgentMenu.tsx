import { createSignal, For, Show } from "solid-js";
import { Bot, Check, Settings } from "lucide-solid";
import { AMPLIFIER, type ExternalAgent } from "../externalAgents";
import { popoverDismiss } from "./popoverDismiss";

/** Chooses who handles the next session from the home screen. */
export function AgentMenu(props: {
  agents: ExternalAgent[];
  selectedId?: string;
  onSelect: (id: string) => void;
  onManage: () => void;
}) {
  const [open, setOpen] = createSignal(false);
  let root: HTMLDivElement | undefined;
  let trigger: HTMLButtonElement | undefined;
  const dismiss = popoverDismiss(() => root, open, () => setOpen(false));
  const choices = () => [
    { id: "", name: AMPLIFIER, detail: "Bundles, delegates and saved history" },
    ...props.agents.map((agent) => ({ id: agent.id, name: agent.name, detail: `${agent.maker} · own sign-in and permissions` })),
  ];
  const selected = () => choices().find((choice) => choice.id === (props.selectedId || "")) || choices()[0]!;
  const close = () => { setOpen(false); trigger?.focus(); };
  return (
    <div ref={root} class="home-location-control home-agent-control" onFocusOut={dismiss} onKeyDown={(event) => { if (event.key === "Escape" && open()) close(); }}>
      <button
        ref={trigger}
        type="button"
        class="home-location-trigger"
        aria-label={`Agent: ${selected().name}`}
        aria-expanded={open()}
        aria-haspopup="menu"
        onClick={() => setOpen((value) => !value)}
      >
        <Bot aria-hidden="true" />
        <span>{selected().name}</span>
      </button>
      <Show when={open()}>
        <div class="home-location-menu" role="menu" aria-label="Agent for this session">
          <For each={choices()}>{(choice) => (
            <button type="button" role="menuitemradio" aria-checked={choice.id === selected().id} classList={{ selected: choice.id === selected().id }} onClick={() => { props.onSelect(choice.id); close(); }}>
              <Bot aria-hidden="true" />
              <span><strong>{choice.name}</strong><small>{choice.detail}</small></span>
              <i aria-hidden="true">{choice.id === selected().id ? <Check /> : null}</i>
            </button>
          )}</For>
          <button type="button" role="menuitem" onClick={() => { setOpen(false); props.onManage(); }}>
            <Settings aria-hidden="true" />
            <span><strong>Manage agents</strong><small>See what is installed or add another</small></span>
            <i aria-hidden="true" />
          </button>
        </div>
      </Show>
    </div>
  );
}
