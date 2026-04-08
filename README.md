# zed-multiagent

> Experimental fork of [Zed](https://github.com/zed-industries/zed) that transforms the agent panel into a multi-tab, multi-agent workspace.

## What is this?

Zed's built-in agent panel supports one conversation at a time. This fork removes that limitation, turning agent chats into first-class workspace citizens that can be tabbed, split, dragged, and persisted — just like files and terminals.

Multiple agents (Claude, Codex, Gemini, or any ACP-compatible server) can run simultaneously, each in its own tab, with their inline diffs coexisting in the same editor.

## Key Changes

### Multi-Tab Agent Workspace

- Agent chats live as real workspace items (`AgentThreadItem` implements `workspace::Item`)
- Full tab lifecycle: open, close, reorder, drag between panes, split views
- Context menus: Close, Close Others, Close All, Rename
- Keyboard navigation: `Ctrl+Tab` / `Ctrl+Shift+Tab` to cycle agent tabs
- Persistent state: tabs, layout, active tab, and session metadata survive restarts

### Multi-Agent Inline Diffs

- A global `AgentDiff` singleton tracks diffs from all open agents simultaneously
- When multiple agents edit the same file, a **source selector** lets you pick which diff to view
- Active agent gets display priority; background agents sorted by recency
- Separate `UnifiedReviewProjection` subsystem merges hunks from multiple sources

### Composer Routing

- Configurable focus behavior: Auto / CurrentSurface / AgentPanel
- Configurable fallback: RestoreLastActive / OpenPanel / NewThread / Noop
- The composer always routes to the correct agent, even across split panes

### Architecture at a Glance

```
Before (upstream Zed):
  AgentPanel → single thread → single inline diff

After (this fork):
  AgentPanel → PaneGroup → multiple AgentThreadItems
                              ↓
                         AgentDiff (singleton)
                              ↓
                    per-editor InlineReviewState
                    with multi-source selection
```

## Modified Crates

| Crate | Scope | What Changed |
|-------|-------|-------------|
| `agent_ui` | Heavy | PaneGroup tabs, AgentDiff singleton, composer routing, sidebar actions |
| `multi_buffer` | Heavy | ReviewSourceId, UnifiedReviewProjection, DiffTransform::DeletedHunk |
| `workspace` | Moderate | Tab indicators, pane navigation, per-window sidebar state |
| `editor` | Moderate | Multi-source inline hunk controls rendering |
| `acp_thread` | Moderate | StatusChanged events, ThreadAttentionState |
| `title_bar` | Minor | Window state sync, sidebar state observer |
| `project` | Minor | Git branch ops, worktree helpers |

## Building

```bash
# Prerequisites (same as upstream Zed)
./script/bootstrap

# Build
cargo build

# Run
./script/zed-local

# Test modified crates
cargo test -p agent_ui
cargo test -p multi_buffer
cargo test -p editor
cargo test -p workspace

# Lint (always use this, not raw cargo clippy)
./script/clippy
```

## Upstream Sync Policy

This fork tracks `zed-industries/zed` as `upstream` and syncs selectively:

- **Bring in**: bug fixes, stability improvements, new APIs, small product features
- **Skip**: changes that conflict with multi-tab architecture or open large maintenance surfaces, I'm trying my best to keep up with Zed pace. 
- **Resolve conflicts**: our changes win for new code; upstream wins for code we didn't modify
- High-risk files during rebase: `agent_panel.rs`, `agent_diff.rs`, `connection_view.rs`

## Current Status

- **Branch**: `multi-tab-chat-experiment`
- **Stage**: Functional MVP with active development
- **Next milestone**: Full decoupling of agent sessions from panel (workspace-only ownership)

### Implemented

- Multiple simultaneous agent chats as workspace tabs
- Split pane support within agent panel
- Multi-source inline diff with source selector
- Full persistence and restoration across sessions
- External agent restart controls
- Per-file line count stats in review view
- Resizable message composer
- Context window usage tracking for ACP agents (wired `UsageUpdate` events to display token consumption in the composer)

### In Progress

- Complete decoupling of ACP sessions from AgentPanel hosting
- Zombie tab cleanup for dead connections
- Tab state consistency hardening
- Restoring AI chat history functionality.  

## Roadmap

### Near-term

- **Panel decoupling** — AgentPanel becomes a pure navigation/control layer; all chat sessions live exclusively in workspace panes (no dual-state between `open_agent_tabs` and Pane items)
- **Zombie tab cleanup** — Reactively remove tabs when their underlying connection dies, via `observe_release()` subscription
- **Tab state hardening** — Fix race condition on rapid tab closes; use Pane as single source of truth for active tab

### Medium-term

- **Usage quota indicators** — Show remaining quota / rate limit status for Claude and Codex directly in the agent tab bar or sidebar
- **Agent sidebar cards** — Refactor the left sidebar to show a card per open agent, each displaying: active/inactive status, pending changes awaiting accept/reject, and a live preview when the agent is working (plan mode summary or a brief stream of the current chat response)
- **Conflict detection** — Highlight when two agents edit overlapping lines in the same file, surfaced in the source selector
- **Tab tearoff** — "Move to New Window" action to extract an agent tab into a separate window while keeping the same project context
- **Tab overflow indicator** — Visual overflow control when more tabs are open than fit in the tab bar
- **Custom agent restore validation** — Check if MCP server is still configured before restoring a custom agent tab

### Long-term / Exploratory

- **Upstream parity** — Keep the fork up to date with `zed-industries/zed` as Zed evolves, minimizing divergence and integration friction
- **Agent orchestration UI** — Higher-level view showing all running agents, their status, and what files each one is touching. 

## Known Issues

- **No chat history support** — Previous conversations are not persisted or recoverable. Each agent tab starts fresh; closing a tab loses the conversation permanently.

## License

Same as upstream Zed — see [LICENSE](./LICENSE).

## Acknowledgments

Built on top of the excellent work by the [Zed team](https://zed.dev). This fork exists for experimentation and personal use; it is not affiliated with Zed Industries.

For the original Zed documentation, see [README-ZED.md](./README-ZED.md).
