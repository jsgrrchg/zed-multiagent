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
- User-resizable composer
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

- Multiple simultaneous agent chats as workspace tabs with split capabilities, able to read and edit files at the same time on the same workspace.
- Split pane support within agent panel
- Multi-source inline diff with source selector, conflict-aware unified review, and per-agent source switching
- Full persistence and restoration across sessions
- Validation during restore so unavailable custom agent sessions are skipped instead of being blindly reopened
- External agent restart controls
- Per-file line count stats in review view
- Resizable message composer
- Context window usage tracking for ACP agents (wired `UsageUpdate` events to display token consumption in the composer)
- Per-thread context window usage tracking
- Sidebar thread entries with live status and diff stats

### In Progress

- Complete decoupling of ACP sessions from AgentPanel hosting
- Zombie tab cleanup for dead connections beyond the current orphan/load-error cleanup
- Tab state consistency hardening around pane ownership and rapid tab transitions
- Restoring AI chat history functionality.

## Roadmap

### Near-term

- **Panel decoupling** — Finish the transition to workspace-owned chat sessions so `Pane` becomes the single source of truth and AgentPanel acts only as navigation/control UI
- **Zombie tab cleanup** — Reactively remove tabs when their underlying connection dies, beyond the current cleanup for orphaned or permanently failed sessions
- **Tab state hardening** — Eliminate remaining edge cases around rapid tab closes, focus restoration, and panel/workspace handoff
- **Chat history restoration** — Bring back conversation history persistence so reopening a thread restores prior messages instead of starting from scratch

### Medium-term

- **Agent sidebar cards** — Build on the current sidebar status/diff summaries with richer per-agent cards showing active/inactive state, pending reviewable changes, and a live preview when an agent is working
- **Unified diff polish** — Improve inline decoration placement and other UX details in the multi-source review flow now that conflict-aware unified review is in place
- **Tab overflow indicator** — Visual overflow control when more tabs are open than fit in the tab bar

### Long-term / Exploratory

- **Upstream parity** — Keep the fork up to date with `zed-industries/zed` as Zed evolves, minimizing divergence and integration friction
- **Agent orchestration UI** — Higher-level view showing all running agents, their status, and what files each one is touching. 

## Known Issues

- **No chat history support** — Previous conversations are not persisted or recoverable. Each agent tab starts fresh; closing a tab loses the conversation permanently.

## License

Same as upstream Zed — see [LICENSE](./LICENSE).

## Acknowledgments

Built on top of the excellent work by the [Zed team](https://zed.dev). This fork exists for experimentation and personal use; it is not affiliated with Zed Industries, use under your own risk.

For the original Zed documentation, see [README-ZED.md](./README-ZED.md).
