# Studio PTY foundation

Terminal sessions are part of Studio and use native tmux on this computer.

## Boundary

`src/terminal/types.ts` is the backend-neutral contract. It names host and
project identity, lifecycle, connection generation, reconnect state, attention,
scrollback cursors, capabilities, and these operations:

- list, create, attach, detach, terminate, and rename;
- capture and older-scrollback paging;
- authorized input and PTY resize.

`TerminalCoordinator` owns concurrent attachments and suppresses callbacks from
an older socket after a reconnect or session switch. Reconnect calls `attach`
again and never calls `create`, so the durable tmux session is not respawned.

## Native local tmux

`NativeTmuxAdapter` is the zero-service backend for a desktop Studio running on
the same machine as tmux. It binds each attachment to tmux's immutable
`%pane_id` and polls bounded pane captures for attachment data;
closing the poller detaches Studio and deliberately leaves tmux running.
Reconnect starts a new poller and never invokes the create command.

Seven desktop-only Tauri commands form the native boundary: list, create,
capture, send, resize, rename, and terminate. Rust launches the local `tmux`
binary with literal argv through `tokio::process::Command` and never invokes a
shell. Session names use the tmux-stable exact subset
`^[A-Za-z0-9_][A-Za-z0-9_-]{0,63}$`; session lifecycle uses exact `=name`
targets while capture and input use the exact session plus the immutable
`%pane_id`. Input text is one literal argv item, named keys are allowlisted,
working directories are canonical absolute directories, and
payload/geometry/capture sizes are bounded in both TypeScript and Rust. Command
text plus Enter is emitted as one literal PTY write. Sessions merely discovered
by Studio advertise resize as unsupported, so passive viewing never changes an
external user's terminal dimensions.

Terminate is exactly `tmux kill-session -t =name`. Studio never calls
`kill-server`, never clears a global selection, and never kills a session on
detach, reconnect, app polling failure, or adapter disposal. Native create
starts the user's default tmux shell; arbitrary shell-backed command templates
are intentionally outside this bridge.

## Work-surface integration

`src/components/TerminalWorkSurface.tsx` keeps host/project sessions in a
compact left rail and gives the remaining pane to a real xterm cell grid.
ANSI redraws remain in-place, the grid fits the available pane, and xterm's
keyboard bytes flow through the authorized interactive-input seam, including
Ctrl+C, Ctrl+D, Escape, arrows, paste, and ordinary typing. There is no second
command composer: clicking the terminal focuses the real session. Native tmux
polling publishes complete replacement frames with cursor position.

Desktop Studio now constructs a native `TerminalCoordinator`, disposes it with
the workbench, and exposes it through the top `Terminal` switcher. The Agent
view stays mounted as durable application state rather than being stopped when
the user supervises terminal work. Command and rename drafts are keyed by
terminal identity, so changing the selected session cannot retarget an existing
draft. New terminals inherit the current local project when one exists. The
same surface supplies an explicit return to Agent.

Terminals on remote hosts are not supported yet. Mobile does not expose a
terminal destination yet: it must first gain OS-backed host credential storage
and signed-device validation. When that boundary exists, route the same
component as a full-height workspace rather than a modal; its session rail and
44-pixel command actions already have a compact layout.
