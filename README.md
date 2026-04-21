# zed-multiagent

> Experimental fork of [Zed](https://github.com/zed-industries/zed) that transforms the agent panel into a multi-tab, multi-agent workspace.

## What is this?

Zed's built-in agent panel supports one conversation at a time. This fork removes that limitation, turning agent chats into first-class workspace citizens that can be tabbed, split, dragged, and persisted — just like files and terminals.

> **Note:** Zed is actively moving toward native parallel-agent support. This fork exists to explore that workflow ahead of time — and to argue that agents belong in workspace tabs, not confined to a side panel, while the official implementation matures.

## Key Changes

### Multi-Tab Agent Workspace

- Agent chats live as real workspace items (`AgentThreadItem` implements `workspace::Item`)
- Full tab lifecycle: open, close, reorder, drag between panes, split views
- Context menus: Close, Close Others, Close All, Rename
- Persistent state: tabs, layout, active tab, pending review tab, and session metadata survive restarts

### Multi-Agent Inline Diffs

- A global `AgentDiff` singleton tracks diffs from all open agents simultaneously
- When multiple agents edit the same file, a **source selector** lets you pick which diff to view
- Active agent gets display priority; background agents sorted by recency
- Separate `UnifiedReviewProjection` subsystem merges hunks from multiple sources *(accuracy limited — see Known Issues)*

### Composer Routing

- Configurable focus behavior: Auto / CurrentSurface / AgentPanel
- Configurable fallback: RestoreLastActive / OpenPanel / NewThread / Noop
- User-resizable composer
- The composer always routes to the correct agent, even when quoting selected lines across split panes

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
| `editor` | Heavy | Multi-source inline hunk controls rendering |
| `acp_thread` | Moderate | StatusChanged events, ThreadAttentionState |
| `title_bar` | Minor | Window state sync, sidebar state observer |
| `project` | Moderate | Git branch ops, worktree helpers |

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
cargo test -p acp_thread
cargo test -p project

# Lint (always use this, not raw cargo clippy)
./script/clippy
```

## Upstream Sync Policy

This fork tracks `zed-industries/zed` as `upstream` and syncs selectively:

- **Bring in**: bug fixes, stability improvements, new APIs, small product features
- **Skip**: changes that conflict with multi-tab architecture or open large maintenance surfaces
- **Resolve conflicts**: our changes win for new code; upstream wins for code we didn't modify
- High-risk files during rebase: `agent_panel.rs`, `agent_diff.rs`, `connection_view.rs`

Keeping pace with Zed's velocity is a best-effort commitment.

## Current Status

- **Branch**: `multi-tab-chat-experiment`
- **Stage**: Functional MVP with active development
- **Next milestone**: Full decoupling of agent sessions from panel (workspace-only ownership)

### Implemented

- Multiple simultaneous agent chats as workspace tabs, each able to read and edit files concurrently within the same workspace
- Split pane support within agent panel
- Multi-source inline diff with source selector and per-agent source switching (see Known Issues for current accuracy limits)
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
- Restoring AI chat history functionality

## Roadmap

### Near-term

- **Zombie tab cleanup** — Reactively remove tabs when their underlying connection dies, beyond the current cleanup for orphaned or permanently failed sessions
- **Tab state hardening** — Eliminate remaining edge cases around rapid tab closes, focus restoration, and panel/workspace handoff

### Medium-term

- **Agent sidebar cards** — Build on the current sidebar status/diff summaries with richer per-agent cards showing active/inactive state, pending reviewable changes, and a live preview when an agent is working
- **Unified diff polish** — Improve inline decoration placement and other UX details in the multi-source review flow now that conflict-aware unified review is in place

## Known Issues

- **High memory usage** — RAM consumption spikes significantly when running 3+ agents across 3+ open projects simultaneously.
- **Inaccurate multi-source inline review** — Diff rendering can be incorrect when multiple agents edit the same file. Use the context menu to manually switch between each thread's snapshot as a workaround.

## License

Same as upstream Zed — see [LICENSE-GPL](./LICENSE-GPL), [LICENSE-APACHE](./LICENSE-APACHE), and [LICENSE-AGPL](./LICENSE-AGPL).

## Acknowledgments

Built on top of the excellent work by the [Zed team](https://zed.dev). This fork exists for experimentation and personal use; it is not affiliated with Zed Industries, use under your own risk.

For the original Zed documentation, see [README-ZED.md](./README-ZED.md).
