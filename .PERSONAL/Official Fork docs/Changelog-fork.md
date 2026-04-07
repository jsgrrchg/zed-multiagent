# 2026-04-07

## ACP session usage updates wired into thread token tracking

- External ACP agents that send `usage_update` notifications, including the Codex and Claude adapters used in the fork, now update `AcpThread::token_usage` instead of being ignored by the ACP session update handler.
- This restores the token-usage signal that the chat composer already uses for its progress ring and tooltip, so external-agent threads can surface context-window usage once the adapter reports it.
- Added a focused `acp_thread` test covering `SessionUpdate::UsageUpdate` to keep the integration from regressing.

# 2026-04-05

## Open absolute chat file links inside Zed

- The chat link handler now recognizes absolute local paths such as `/Users/.../file.rs#L10` in streamed Markdown replies, opens them in Zed instead of delegating them to macOS, and keeps line targeting when a `#L...` fragment is present.
- The same fallback now also covers absolute `file://` mentions that are not already attached to the current project, so local file links open in a tab even when they come from outside the active worktree.

# 2026-03-26

## Manual restart of external agents from configuration

- The `Agent Configuration` view now shows the real connection status of each external agent (`Disconnected`, `Connecting`, `Connected`) instead of assuming every installed agent is active.
- Added a restart/reconnect button per external agent, wired to `AgentConnectionStore::restart_connection(...)`, to restart the session without uninstalling or editing settings.
- While an agent is already reconnecting, the action is disabled and the visual state switches to explicit reconnection feedback.

## Per-window sidebar state centralization

- Introduced `workspace_sidebar_state` as a global per-window registry that tracks whether the sidebar is open or closed independently for each window.
- This replaces the previous approach where sidebar visibility was tied to a single shared state, which caused toggling in one window to affect others.
- Modified files: `crates/workspace/src/workspace_sidebar_state.rs` (new), `crates/workspace/src/workspace.rs`, `crates/title_bar/src/title_bar.rs`.

## Test setup cleanup

- Fixed test setup in `agent_ui` to remove stale imports and align test helpers with the current architecture after recent refactors.

# 2026-03-25

## Paste external context into the composer and preserve cursor when editing

- `MessageEditor` now converts `ExternalPaths` pasted from the clipboard into real composer context: files and folders become `@...` mentions, and supported local images are inserted as attachments when the thread allows it.
- Added specific coverage for this external paste flow and reused the same resolver for images pasted from system paths.
- Also fixed editing of queued messages so the cursor and selection no longer jump or get lost when reopening a pending draft.

## Immediate absorption of linked workspaces and cleaner navigation

- When opening threads associated with linked worktrees, the sidebar now immediately absorbs redundant workspaces instead of leaving transient duplicates while the state finishes hydrating.
- `workspace` stopped duplicating identical entries in navigation history, reducing loops when switching between tabs, chats, and related workspaces.
- `ThreadView` added more convenient shortcuts for excerpts, making it smoother to jump between references within the chat.

## Manual plan clearing from the thread view

- The `Plan` block in the chat now has an explicit button to clear the entire plan from the UI, without depending on the provider to re-emit it.
- The action clears the local `AcpThread` state and leaves the rest of the header/expander panel intact.

## Sync and ports from the 2026-03-25 batch

- Absorbed a broad batch of cherry-picks from upstream around language, UI, and platform: extraction of `language_core`/`grammars`, Vim/Emacs modeline support, highlight improvements, interleaved subscription fix, git status in `project_panel`, Git Graph flicker, `space` fix in the sidebar search editor, and call location update in multi-workspace.
- On the agent/ACP side, useful follow-ups also landed: archive download cleanup, `.tar.bz2` support for agent server downloads, fix for editing thread titles, `CompletionIntent` moved to `language_model`, ACP log toggle only from the header, reordering of organization items in the `title_bar`, and removal of Sweep Integration.
- Also brought in the `GitWorktree` icon variant (partial cherry-pick from upstream) for visual support of linked worktrees in the sidebar and project panel.

# 2026-03-24

## Workspace, panel, and remote path stability

- Follow-ups from the multi-workspace work landed: a race where a deleted workspace could "resurrect" through serialization, a crash when moving panels, and `title_bar` misalignment when moving a workspace between windows.
- Also hardened `PathList` comparison to ignore display order and fixed the ACP `spawn directory` in remote environments, closing several cases where the attach depended on intermediate state or fragile metadata.
- The `title_bar` avatar now shows the organization name when it's not the personal one, aligning with the account/organization changes that came from upstream.

## Agent and runtime follow-ups

- Marked `Subagent` intent in child completions and tolerated the model returning arrays serialized as strings when responding to editing flows.
- Additional support and runtime adjustments that affect the fork even though they aren't experiment-specific also landed: terminal toggle tooltip, password visibility in remote connections, cleanup of subtly discarded previews, and new LiveKit SHA.

## Editor/settings/platform ports from the 2026-03-24 batch

- Integrated various upstream fixes: semantic tokens in Python/JS, settings keybinding, context menu jitter in git, correct status icon hiding in `git_ui`, symlinked worktree root on Windows, transition between Helix/Vim modes without an intermediate step, and UI improvements in branch/stash/worktree pickers.

# 2026-03-23

## Workspace movement between windows and more robust thread attach

- Enabled moving entire workspaces to a new window without losing the bridge with the sidebar/agent.
- Opening threads on linked git worktrees now waits for the worktree state to be actually available before attaching the session, preventing premature attaches on incomplete data.
- Agent branch diffs are now aligned with the same default branch used by the rest of the project, eliminating discrepancies between the chat and the git UI.

## Provisional titles and follow-ups from the 2026-03-23 batch

- The fork stopped resetting provisional titles if the thread already has a valid one, closing an edge case introduced by adopting provider titles.
- `unbind` support in keymaps landed, Helix `reflow` now respects `preferred_line_length`, and a fallback for closing the sidebar even when focus is on another surface was brought in.
- Useful day-to-day improvements for the fork were also absorbed: side-by-side diff in clipboard selection diff, respect for titlebar config on Linux, parallel tool calling for compatible models in `open_ai`, and minor fixes in `deepseek`/semantic tokens.
- Also ported two editor fixes: code actions are now preserved when formatters fail, and the subtle-mode edit prediction preview was fixed to display correctly.
- Fixed `close_session` save task return types to correctly await the final save, closing a gap where the async save could silently become a no-op.

# 2026-03-22

## Message editor in Markdown mode

- The agent thread `message_editor` was explicitly configured with Markdown language, aligning highlighting, pairs, and tooling with the actual composer content.

# 2026-03-21

## Message editor resize test repair

- Fixed the composer resize tests so they once again cover the behavior introduced with the resizable composer without false negatives from subsequent changes in `ThreadView`.

# 2026-03-20

## Upstream sync 2026-03-20 closed in the fork

- Closed the `upstream/main` cut from `2026-03-20` with **17 commits integrated manually or via cherry-pick** and **5 discarded** due to incompatibility with the fork's architecture.
- To integrate `702b5ddf4b`, its prerequisite from the previous cut, `01fe4f694e`, was also brought in, leaving the new Wayland/Linux screen-sharing path in `livekit_client` consistent.
- Most of the batch was absorbed without touching the fork's `workspace-first` architecture; where upstream diverged significantly (`sidebar`, `ThreadMetadataStore`, background thread retention), the decision not to port was explicitly documented.

## ACP, agents, and terminal permissions

- `AcpThread` now applies titles sent by the provider via `SessionInfoUpdate.title`, replacing the local provisional title and refreshing tabs/sidebar/review pages when the definitive session name arrives.
- ACP process startup was aligned with the workspace-first model: agent servers now use a `cwd` derived from `Project` instead of relying on local panel assumptions.
- The `update_plan` tool was enabled for the native agent and wired to the existing plan UI, behind the corresponding feature flag.
- Terminal authentication support in ACP was formalized: `AgentConnection` exposes `terminal_auth_task`, `AcpConnection` resolves first-class terminal methods and legacy fallback via `_meta["terminal-auth"]`, and `connection_view` stopped parsing that meta directly.
- `terminal` tool permissions now support per-subcommand/pattern granularity in pipelines, instead of remaining at an overly global allow/deny for compound commands.
- Minor ACP/agent UI ecosystem adjustments were also incorporated: the registry shows agent websites and `"resolve with agent"` is no longer offered to collab guests.

## UI, editor, and platform fixes brought from upstream

- Real support for `disabled` states in app menus was integrated, including GPUI plumbing, title bar visual fallback, and context menus.
- The minimal compatibility fix for macOS `x86_64` in `gpui_macos` was also integrated, aligning the Objective-C `setEnabled_` call with the `BOOL` type expected by Cocoa.
- The `MultiBuffer` coordinate fix in clipboard diff (`git_ui`) was manually ported, correcting the conversion between multibuffer visual points and real buffer points in non-trivial selections.
- Isolated stability and platform/runtime fixes were incorporated: surface validation in `wgpu`, panic from `JoinError::Cancelled` in `gpui_tokio`, and the ability to open keymap/settings UI even without an active window.

## Other direct ports from the batch

- The screen-sharing cleanup for LiveKit on Linux/Wayland was incorporated, removing the separate feeder thread once the necessary prior base was brought in.
- Two keybindings/editor details were adjusted: Helix `reflow` alias for `vim rewrap` and correction of the default split binds in Helix.
- The partial JSON escaping fix in streaming within `language_models` was integrated.

## Documented sync decisions

- The sidebar/workspace commits (`268f1d2917`, `93a226df0c`) and commits tied to upstream's `ThreadMetadataStore` (`5b0af8de90`, `d30ceba879`) were discarded as incompatible with the fork.
- `53db8891f0` was also discarded: upstream retains conversations with an internal `background_threads` cache, but this fork persists and recovers state from `workspace`/tabs/`ConnectionView`, so the lifecycle model doesn't match.

## Additional upstream ports in the 2026-03-20 batch

- Ported upstream commit `70a742eadc`: suppress merge conflict notice while agent runs, preventing UI noise during active generation.
- Ported upstream commit `70a5669842`: preserve ACP default config on load/resume, avoiding config resets when restoring agent sessions.
- Ported upstream commit `cbc39669b4`: remove `std::fs::read_link` in fs, aligning with upstream's platform abstraction improvements.
- Ported upstream commit `ee8ecfa47c`: make subscription text exhaustive, closing a match arm gap in event handling.

# 2026-03-19

## Include ignored/hidden files in the composer @ menu

- Enabled `include_ignored: true` in `search_files()` of the completion provider, so the composer @ menu includes git-ignored files (dotfiles like `.env`, `.github/`, etc.).
- Previously they were only included if the worktree root was ignored (almost never). Now all worktree files are candidates in the fuzzy search.
- Modified file: `crates/agent_ui/src/completion_provider.rs`.

## Edit prediction conflict state removed

- Removed the edit prediction conflict state from the editor, which was causing stale visual artifacts when predictions overlapped with agent-generated diffs.
- This simplifies the editor's prediction lifecycle and aligns it with the fork's multi-agent inline diff model.
- Modified file: `crates/editor/src/editor.rs`.

## rustfmt applied to agent_ui, editor, and multi_buffer

- Applied automatic `rustfmt` formatting to 5 files: `agent_diff.rs`, `agent_panel.rs`, `editor.rs`, `multi_buffer.rs`, and `multi_buffer_tests.rs`.
- Purely cosmetic changes: long lines broken up, closure and chain call indentation, function parameter alignment.
- No functional changes; style alignment with the repo only.
- Modified files: `crates/agent_ui/src/agent_diff.rs`, `crates/agent_ui/src/agent_panel.rs`, `crates/editor/src/editor.rs`, `crates/multi_buffer/src/multi_buffer.rs`, `crates/multi_buffer/src/multi_buffer_tests.rs`.

# 2026-03-18

## Re-export of built-in agent names in `agent_servers`

- Centralized the constants `CLAUDE_AGENT_NAME`, `CODEX_NAME`, and `GEMINI_NAME` in the `agent_servers` crate as the canonical source, instead of importing them from `project::agent_server_store`.
- Updated imports in `agent_ui` (`agent_panel.rs`, `agent_ui.rs`, `acp_onboarding_modal.rs`, `claude_agent_onboarding_modal.rs`) and in `agent_servers` (`acp.rs`, `custom.rs`).
- Reduces coupling between crates and cleans up the dependency structure.
- Main files touched: `crates/agent_servers/src/acp.rs`, `crates/agent_servers/src/agent_servers.rs`, `crates/agent_servers/src/custom.rs`, `crates/agent_ui/src/agent_panel.rs`, `crates/agent_ui/src/agent_ui.rs`.

## Thread saving on agent session close

- Refactored the thread saving logic by extracting `spawn_thread_save()` as a reusable method, eliminating duplication.
- `close_session()` now saves the thread's draft prompt before closing and waits for the save to complete (previously it returned immediately).
- Added test `test_close_session_saves_latest_draft_prompt` to validate that the draft is not lost on session close.
- Modified file: `crates/agent/src/agent.rs`.

## "Close All Projects" action in the sidebar

- Added `close_all_projects()` to the sidebar, which closes all inactive workspaces and removes all worktrees from the active workspace.
- Added a "Close All Projects" button in the sidebar header, visible only when there are open projects.
- Added test `test_close_all_projects_clears_workspaces_and_worktrees`.
- Modified file: `crates/agent_ui/src/sidebar.rs`.

## Thread history conditioned on agent support

- Added a `supports_history` flag determined at connection time based on whether the agent provides a valid session list.
- The history UI now shows "This agent does not support viewing archived threads" when the agent doesn't support it, instead of a contextless empty list.
- Added differentiated states in the archive view: no support, no threads, no search results.
- Modified files: `crates/agent_ui/src/agent_connection_store.rs`, `crates/agent_ui/src/agent_panel.rs`, `crates/agent_ui/src/connection_view.rs`, `crates/agent_ui/src/threads_archive_view.rs`.

## Immediate thread settings application during generation

- Thread settings (model, profile, thinking mode) are now applied immediately during active generation instead of being queued until the turn ends.
- Added `refresh_turn_tools()` to recalculate available tools mid-turn when settings change.
- Removed the disabled state from the model selector, profile selector, and thinking toggle during generation; the user can now change configuration on-the-fly.
- Added test `test_mid_turn_model_and_settings_refresh`.
- Modified files: `crates/agent/src/thread.rs`, `crates/agent_ui/src/connection_view/thread_view.rs`, `crates/agent_ui/src/model_selector_popover.rs`, `crates/agent_ui/src/profile_selector.rs`.

## Improved keyboard navigation in the sidebar

- Added `FocusSidebarFilter` action to move focus to the sidebar's filter/search editor.
- Up arrow from the first entry now clears the selection and returns focus to the filter, instead of getting stuck.
- Down arrow from the filter auto-focuses the sidebar and selects the first entry.
- Enter in the filter searches or confirms the first entry.
- Added default keybindings for Linux, macOS, and Windows.
- Main modified file: `crates/agent_ui/src/sidebar.rs`.

## Various improvements ported to the sidebar (follow-ups)

- Added "Toggle Threads Sidebar" action to the agent panel menu to control the visibility of the threads sidebar.
- Improved content block extraction in the thread view to correctly handle resource links (`@resourcename`) alongside text.
- Already-open workspaces are now excluded from the recent projects picker, avoiding duplication when reopening.
- The exclusion propagates from `title_bar.rs`, which collects the IDs of open workspaces and passes them to the recents popover.
- Modified files: `crates/agent_ui/src/agent_panel.rs`, `crates/agent_ui/src/connection_view/thread_view.rs`, `crates/recent_projects/src/recent_projects.rs`, `crates/title_bar/src/title_bar.rs`.

## Status indicators in collapsed project headers

- When a project group is collapsed in the sidebar, the header now shows: a spinning icon if there are running threads, a warning icon with tooltip if there are threads waiting for confirmation.
- Separated the visual representation of "waiting for confirmation" as a distinct icon from the running indicator.
- Pre-computed `has_running_threads` and `waiting_thread_count` at the workspace level to avoid redundant calculations during rendering.
- Modified files: `crates/agent_ui/src/sidebar.rs`, `crates/ui/src/components/ai/thread_item.rs`.

## Reuse of archived thread workspaces across windows

- Added `find_workspace_across_windows()` which searches for matching workspaces in all open windows, not just the current one.
- When activating an archived thread, it now checks the current window first and then the others; if it finds a workspace with the same paths, it reuses it.
- Added `activate_thread_in_other_window()` to activate existing windows and load the thread there instead of duplicating.
- Added tests to validate cross-window reuse and local window preference.
- Modified file: `crates/agent_ui/src/sidebar.rs`.

## Original prompt cleanup after worktree creation

- After successful worktree creation, the message editor now clears the prompt text in addition to resetting `worktree_creation_status`.
- Prevents stale input from remaining visible in the editor after completing the operation.
- Modified file: `crates/agent_ui/src/agent_panel.rs`.

## Unified timestamp formatting in sidebar and history

- Extracted `format_history_entry_timestamp()` as a public utility function in `threads_archive_view.rs` to eliminate duplication.
- Improved granularity by adding a "days" format (`{}d`) between hours and weeks, which was missing in one of the implementations.
- Both locations (sidebar and archive view) now use the same formatting logic.
- Modified files: `crates/agent_ui/src/sidebar.rs`, `crates/agent_ui/src/threads_archive_view.rs`.

## Direct item lookup fix in active pane

- Replaced the index-based search for items in the active pane with a direct item lookup by entity identity.
- The previous approach used linear index scanning, which could return the wrong item when pane contents changed between the lookup and the access (e.g., during rapid tab switches or concurrent updates).
- This is a foundational fix for the multi-tab architecture's reliability.
- Modified file: `crates/agent_ui/src/agent_panel.rs`.

## Keyboard navigation and Vim mode in the sidebar

- When the search filter is focused in Vim mode, it automatically switches to insert mode.
- Added `SelectChild` and `SelectParent` actions to expand/collapse entries with arrow keys.
- Implemented `ToggleFold`, `FoldAll`, and `UnfoldAll` to manage collapsed groups.
- Enabled modal editing (Vim mode) in the filter editor.
- Added Vim keybindings for sidebar navigation.
- Modified files: `crates/agent_ui/src/sidebar.rs`, Linux/macOS/Windows keymaps, and `vim.json`.

# 2026-03-16

## Incremental inline diff recalculation per buffer (dirty flags)

- Implemented a per-buffer dirty flag in `AgentDiff` to avoid recalculating the inline review state of **all** editors when only one agent modifies a file.
- Added `dirty_buffers: HashSet<WeakEntity<Buffer>>` to `WorkspaceThreads`.
- The `ActionLog` observer (hot path that fires on every hunk change) now marks only the affected action_log's buffers as dirty before calling `update_reviewing_editors()`.
- `update_reviewing_editors()` drains the dirty buffers at the start: if there are dirty buffers, it only processes editors for those buffers (incremental update); if empty, it does a full recalc (original behavior).
- During incremental updates, cleanup of "unaffected" editors is skipped because only a subset of buffers was processed.
- The remaining 9 callers (settings change, sync_workspace_threads, register_workspace, thread events like TitleUpdated/Stopped/Error, etc.) continue with full recalc since they are infrequent events.
- Impact: imperceptible with few agents, but prevents performance degradation with 5+ agents and 20+ open files.
- Modified file: `crates/agent_ui/src/agent_diff.rs`.
- Diagnostic updated in `.PERSONAL/Diagnósticos/inline-diff-review-page.md` (section 5.1 marked as IMPLEMENTED).

## Background thread ordering by recency in inline review

- Background threads in the source selector are now ordered by most recent activity first, instead of by creation order.
- Added `last_activity: Instant` to `TrackedThread`, automatically updated when the thread's ActionLog changes or when `NewEntry`/`EntryUpdated` events with diffs are received.
- Finding: `AcpThread` doesn't have `last_modified()` — the decision was made to track activity directly in `TrackedThread` with `std::time::Instant`, which is synchronous and doesn't require async APIs.
- Added helper `touch_tracked_thread()` to update the timestamp from `handle_acp_thread_event`.
- In `update_reviewing_editors()`, the filter+chain pattern was replaced with a sorted list: active thread first, then background threads by `last_activity` descending.
- Modified file: `crates/agent_ui/src/agent_diff.rs`.
- Diagnostic updated in `.PERSONAL/Diagnósticos/inline-diff-review-page.md` (section 5.2 marked as IMPLEMENTED).

# 2026-03-15

## Agent tab restoration by actual surface

- Completed phases 3, 4, and 5 of the `plan-restauracion-tabs-agente-workspace-vs-panel.md` plan to align persistence and restoration with the actual visual surface of each session.
- In phase 3, `AgentPanel::load(...)` stopped using `open_agent_tabs` and `last_active_thread` as fallback when serialized `items` already exist. From now on, if the panel state already describes its real layout, the panel restores only those resident tabs and no longer reclaims sessions moved to the `workspace`.
- In phase 4, panel persistence stopped blindly serializing all `open_agent_tabs` entries: `open_agent_tabs`, `active_agent_tab`, and `last_active_thread` are now saved only for sessions that still have an `AgentThreadItem` inside the panel's `PaneGroup`.
- With this change, a session moved to the `workspace` can still exist as logical state in memory, but it's no longer duplicated in the panel's persisted state nor can it be rehydrated twice on restart.
- In phase 5, regression coverage closer to a real restart was added: validates the round-trip where one session stays in the panel, another moves to the `workspace`, the full state is persisted, and each one is restored to its correct surface without duplication.
- Auxiliary cases introduced during the fix were also covered: state with `items` present but empty panel, and panel serialization explicitly excluding tabs whose visual ownership already migrated to the `workspace`.
- Main files touched: `zed/crates/agent_ui/src/agent_panel.rs`.
- Verification: `cargo check -p agent_ui --lib` passed.
- Verification: `cargo check -p agent_ui --tests` passed.
- Validation limitation: `cargo test -p agent_ui ...` remains blocked in this environment due to the native link failure with `livekit/webrtc`, unrelated to these changes.

## Progressive decoupling of the legacy panel toward the workspace

- Continued pushing the agent experience toward `workspace-first`, reducing functional dependencies on the legacy `AgentPanel` without eliminating it yet.
- `AddSelectionToThread` stopped prioritizing the last open tab of the side panel: it now resolves the most recently active `AgentThreadItem` in the workspace first and only falls back to the legacy panel.
- With this change, the contextual `Add to Agent Thread` action behaves according to the new multi-tab UX in the workspace, instead of injecting context into a stale panel session.
- Also fixed `UI Font Size` propagation so it once again affects agent messages in the workspace: the rerender is no longer limited to diff editors, and temporary font size overrides were separated from `Buffer Font Size`.
- In parallel, the legacy panel's crash path was mitigated: auto-creation of a thread on activation was removed, `OpenAgentPanel` now defers focus, and creation from its menu stopped opening threads through direct panel routes, reusing workspace actions instead.
- The workspace toolbar absorbed more useful controls from the panel: `History`, `Settings`, `Rules`, `Profiles`, `Add More Agents`, and `Toggle Threads Sidebar` now live in the agent item's top bar.
- The last visible step in this migration was moving the long thread creation menu to the workspace `+` button. That button now replicates the list of `Zed Agent`, `Text Thread`, available external agents, and `Add More Agents`, instead of launching only a single direct action.
- With this, the legacy panel remains present as a technical compatibility layer, but it no longer concentrates the main entry points for creating sessions or attaching selection to the active chat.
- Verification: `cargo check -p agent_ui --quiet` passed on the incremental changes in this batch.

# 2026-03-14

## Return of agent tabs from workspace to the side panel

- Fixed the case where an agent chat tab could leave the `AgentPanel` for the workspace but had no clear surface to return to the side panel.
- The cause was structural: when moving the `AgentThreadItem` out of the panel, `AgentPanel` would transition to `ActiveView::Uninitialized`, and in that state it stopped rendering its internal panes. In practice, the panel had no visible drop target to reinsert that tab.
- Added a specific drop target for `DraggedTab` of `AgentThreadItem` when the panel is in states without an active thread view (`Uninitialized`, `History`, `Configuration`).
- That drop target doesn't open the door to arbitrary workspace tabs: it only accepts agent tabs and reinjects them into the panel's `active_pane` using the standard `Pane::handle_tab_drop(...)` flow.
- With this, the `panel -> workspace -> panel` round-trip is supported again without needing to turn the agent panel into a full `Workspace`.
- A regression was added in `agent_panel.rs` that models the complete round-trip: moving a tab from the panel to the workspace, leaving the panel in `Uninitialized`, and then restoring the same session to the panel.
- Partial verification: `cargo fmt --package agent_ui` passed.
- Validation limitation: `cargo test -p agent_ui test_workspace_agent_tab_can_return_to_panel --lib` couldn't run due to preexisting compilation errors in `crates/agent_ui/src/composer_routing.rs` (broken imports and private types), unrelated to this change.

## Activity indicator restored in agent tabs

- Restored the status dot in agent chat tabs opened in `Pane`, which had been lost when migrating from the custom tab strip to the standard workspace tab system.
- `workspace::Item` now exposes a specific `tab_indicator(...)` hook, and `Pane` queries it before the generic file indicator fallback (`dirty/conflict`), so an item can provide its own visual signal without reverting to custom tabs.
- `AgentThreadItem` now publishes a visual state derived from the active thread: `Running`, `WaitingForConfirmation`, `Error`, or `Completed`.
- The tab presentation ended up as follows: fixed accent dot when the agent is working, warning dot with soft pulse when awaiting user approval, fixed red dot on error, and no indicator when idle.
- The state derivation logic was unified with the sidebar, so tabs and the side listing no longer diverge in their interpretation of `Generating`, `had_error`, or `waiting_for_confirmation`.
- A new `AcpThreadEvent::StatusChanged` event was added in `acp_thread`, emitted when the thread's real attention state changes, including execution, error, and pending authorization transitions.
- `ConnectionView` now translates that change to `TabStateChanged`, closing the original regression: the tab refreshes not only when the title changes, but also when the agent's operational state changes.
- `agent_diff.rs` was also adjusted to account for the new event without breaking exhaustiveness in existing matches.
- Regressions were added in `connection_view.rs` to cover three cases: base tab metadata, indicator on/off when passing through `Running`, and `WaitingForConfirmation` state with visible indicator.
- Verification: `cargo check -p agent_ui` passed.
- Verification: `cargo test -p workspace test_consumed_drop_clears_split_preview --lib` passed.
- Validation limitation: `cargo test -p agent_ui ...` still can't link in this environment due to missing native symbols from `webrtc_sys/livekit`, unrelated to this change.

## Fix for duplicated composer resize between chats in split

- Fixed a bug introduced after `Refactorización agent tabs splitview`: when dragging the composer's resize handle in a visible chat, another chat open in parallel could inherit the same drag and rise or drop to the same level.
- The cause was in `ThreadView`: the resize handle's drag used a payload without an origin identity, and GPUI's `on_drag_move` is delivered in capture to any listener of the same drag type. If another `ThreadView` still had `drag_start_height` and `drag_start_y`, it would also react.
- The composer handle now drags an explicit owner (`EntityId` of the `ThreadView`) and each `ThreadView` ignores drags whose owner doesn't match its own entity.
- Transient resize state (`drag_start_height`, `drag_start_y`) is also cleaned up on mouse release, so contamination between successive interactions is prevented.
- A regression was added in `agent_panel.rs` that sets up two chats in split, leaves old resize state in one, and verifies that dragging the other's handle doesn't resize it.
- Verification: `cargo check -p agent_ui --tests` passed.
- Validation limitation: `cargo test -p agent_ui ...` still can't complete in this environment due to the native link failure with `webrtc_sys/livekit`, unrelated to this fix.

## Drops to the composer from agent chats

- Changed the drag/drop policy so an `AgentThreadItem` can declare itself as a real attachment drop target for the composer, both inside the `AgentPanel` and when the chat lives in workspace panes.
- Added `can_consume_drop(...)` to `workspace::Item`, with the explicit goal of distinguishing between a drop that the item wants to absorb and a drop that `Pane` should continue treating as a split or normal opening.
- `Pane` now queries that intent before calculating `drag_split_direction`; if the active item consumes the drop, the split preview turns off and no attempt is made to open another pane inside the chat.
- `AgentThreadItem` now consumes three types of drops for the composer: `DraggedSelection`, `ExternalPaths` in local projects, and `DraggedTab` representing files or items with `project_path`.
- An explicit exclusion was maintained for `DraggedTab` of another `AgentThreadItem`, so dragging chat tabs continues to work as normal movement/reordering and not as accidental attachment.
- The concrete logic of "this can be attached to the composer" and "this is how it's inserted into the composer" was extracted into reusable helpers in `ConnectionView`, and the chat's visual overlay now reuses those same helpers instead of duplicating conditions.
- The change aligns both important contexts: agent chats in the left panel and agent chats opened in the work area now share the same drop semantics.
- A regression was added in `workspace::pane` to fix the base case: if the active item consumes the drop, the split preview must be cleared instead of persisting.
- Verification: `cargo test -p workspace test_consumed_drop_clears_split_preview --lib` passed.
- Validation limitation: `cargo check -p agent_ui --lib` still fails due to preexisting errors in `crates/agent_ui/src/connection_view/thread_view.rs` (`message_editor_resize_handle_debug_selector` and `DraggedMessageEditorResizeHandle: Render`), unrelated to this change.

# 2026-03-13

## Resizable composer in AI chat

- Replaced the binary expand/collapse state of the composer with an optional manual height within `ThreadView`, so the editor can grow or shrink without breaking the panel layout.
- Added a resize handle on the top edge of the composer; dragging it recalculates the height within the agent panel with reasonable minimum and maximum limits.
- `Plan`, `Edits`, edited files, and other widgets that appear above the composer didn't change logic or ownership: they continue rendering above the bottom block and shift along with the resized composer.
- Unified the editor mode configuration in a single helper, preventing the render from forcing `AutoHeight` again and overriding the composer's manual state.
- Eliminated the implicit editor expand reset on message send, so the composer's manual height is preserved during normal thread flow.
- Tests were added in `connection_view.rs` to cover the manual height toggle and its persistence after sending a message.
- Verification: `cargo check -p agent_ui --tests` passed.
- Validation limitation: `cargo test -p agent_ui ...` remains blocked by the `webrtc-sys/libwebrtc` link error in this environment.

### Post-review corrections for the resizable composer

- Fixed a layout bug: the resize clamp no longer uses the total `ThreadView` height, but the actual conversation height as the growth budget. With this, the composer stops incorrectly competing with `Plan`, `Edits`, callouts, and other fixed blocks that live above it.
- Added explicit measurement of the conversation area during render so the resize only consumes shrinkable conversation space and preserves the thread's top block.
- Fixed an empty state bug: `ExpandMessageEditor` is now ignored in `AgentV2` when the thread is empty, and the render also ignores any manual height in that state.
- An additional test was added to ensure the `AgentV2` empty state is not contaminated by the composer's manual state.
- Post-verification: `cargo check -p agent_ui --tests` passed again after these corrections.

## Tab unification with the panel's top bar

- Integrated the ACP tab bar within the same `AgentPanel` header, eliminating the second separate strip when tabs are open.
- The visual header height was kept the same as the existing one, reusing `Tab::container_height(cx)` and leaving Zed's buttons (`+`, `Recent`, `...`, and side toggle) intact.
- Tabs now occupy the central span of the header with horizontal scroll; the side controls remain fixed to prevent layout collapse.
- In the subsequent review, a functional regression was fixed: the active tab once again shows the thread title's inline editor, so the visual unification didn't remove manual name editing.
- The previous branch for states without visible tabs (`Uninitialized`, `TextThread`) and for the empty `AgentV2` variant was preserved, avoiding mixing behaviors that already worked.
- Verification: `cargo check -p agent_ui` passed.

## Post-review coherence adjustments

- Pinned each ACP tab's stable identity to the root thread (`parent_thread`) of its `ConnectionView`, instead of recalculating it from the active internal session. This prevents a tab from mutating its key when navigating to subagents or back to the parent.
- The composite identity `{agent_type, session_id}` was maintained as the logical key for reactivating open tabs and for the sidebar to query `is_background_thread(...)` with both fields.
- `ConnectionView::title()` now returns the real title of the connected root thread; the tab bar no longer always falls back to the agent name because it received `"New Thread"` as a permanent placeholder.
- `agent_tab_title`, `agent_tab_cwd`, and the serialization of open tabs were aligned with the root thread of the session represented by the tab.
- Verification: `cargo check -p agent_ui --lib` passed.
- Validation limitation: running `cargo test -p agent_ui` remains blocked by the `webrtc-sys/libwebrtc` link error in this environment.

## Phase 1 closed in `AgentPanel`

- Migrated internal state from `active thread + background_threads` to `open_agent_tabs + active_agent_tab_key`.
- `load_agent_thread` now reactivates already-open ACP tabs using a composite key of `agent_type + session_id`.
- Inactive ACP sessions remain open as logical tabs even though the visual tab bar doesn't exist yet.
- `serialize` and `load` now persist/restore open tabs and the active tab; this pulls forward part of Phase 4 to keep Phase 1 coherent.
- Adjusted the usage of `selected_agent`/toolbar/history to take the effective agent from the active ACP tab.
- Updated `agent_panel.rs` tests for the new model and added coverage for open tab serialization.
- Verification: `DOCS_RS=1 cargo check -p agent_ui --lib` passed.
- Validation limitation: the full `agent_ui` tests couldn't finish due to a `webrtc-sys` link problem under the `DOCS_RS=1` workaround.

## Phase 2 closed in `AgentPanel`

- Added a visual ACP tab bar integrated in the panel header using `ui::Tab` inside a custom horizontal strip.
- Each visible tab shows the active ACP's name; the thread title still exists for serialization, restoration, and other panel views, but isn't used as the main visible text within the tab strip.
- The bar allows reactivating open sessions with a click and closing individual tabs from their close button.
- When closing the active tab, the immediate neighbor is selected; when closing the last tab, the panel returns to the empty state.
- Closing is blocked while the session is still generating and explicit feedback is shown to the user.
- Point coverage was added for closing active tabs and returning to `Uninitialized` when closing the last tab.
- Verification: `DOCS_RS=1 cargo check -p agent_ui --lib` passed.
- Validation limitation: `agent_ui` tests remain blocked by a link error in `webrtc-sys/libwebrtc` when building the test target.

## Phase 3 closed in `AgentPanel`

- `new_thread` now opens a new ACP tab using the panel's effective agent, instead of always assuming `NativeAgent`.
- `ThreadHistoryView`, `History::AgentThreads`, and `HistoryEntryElement` now propagate/preserve the correct `Agent` for each session when reopening threads from history and recents.
- The recents menu stopped depending on `selected_agent_type`; it now loads each session with its explicit agent.
- Hardened the old format restoration fallback (`last_active_thread`) to reconstruct the agent from `agent_type` instead of depending on mutable panel state.
- A test was added to ensure that `load_agent_thread` reactivates an existing tab with its explicit agent even when `selected_agent_type` is stale.
- Audit of `sidebar.rs`: session opening from the sidebar already passed the correct agent, so no functional change was required.
- Verification: `DOCS_RS=1 cargo check -p agent_ui --lib` passed.
- Validation limitation: `cargo test -p agent_ui test_open_tab_reactivated_via_load -- --exact` still fails at link time due to `webrtc-sys/libwebrtc`, so test validation was blocked by the environment.

## Phase 4 closed in `AgentPanel`

- Fixed open tab restoration to preserve the serialized order on reload; the active tab no longer gets artificially moved to the end of the bar.
- Persistence by `workspace_id`, `open_agent_tabs`, `active_agent_tab`, and the legacy fallback `last_active_thread` were audited and made coherent with the visible tab bar.
- A round-trip test was added to restore multiple open tabs and reactivate the tab serialized as active without altering the visible order.
- Verification: `DOCS_RS=1 cargo check -p agent_ui --lib` passed.
- Validation limitation: `cargo test -p agent_ui test_load_restores_open_tabs_order_and_active_tab -- --exact` still fails at link time due to `webrtc-sys/libwebrtc`, so test execution was blocked by the environment.

## Phase 5 closed in review/activity integration

- Fixed the integration between ACP tabs and `AgentDiff`: when switching tabs, the active review thread now resyncs from `AgentPanel` instead of remaining tied to the last `ThreadView` created.
- A test helper was added in `agent_diff.rs` and coverage was extended in `agent_panel.rs` to verify that reactivating a tab also rebinds `AgentDiff` to the correct thread.
- `OpenAgentDiff` and the recent mention/context flow were audited against the active tab model.
- Verification: `DOCS_RS=1 cargo check -p agent_ui --lib` passed.
- Validation limitation: `cargo test -p agent_ui test_open_tab_reactivated_via_load -- --exact` still fails at link time due to `webrtc-sys/libwebrtc`, so test execution was blocked by the environment.

## Post-implementation ACP tab adjustments

- Changed the visual fallback for tabs to use the ACP's friendly name (`Zed Agent`, `Claude`, `Codex`, `Gemini`, etc.) by reusing the `agent_display_name` infrastructure and agent registry, instead of showing the agent's internal tag.
- Then simplified the visible text in the bar: ACP tabs now always show only the ACP name and no longer alternate with the thread title within the tab strip.
- Stabilized the visual width of tabs to prevent the selected tab from compressing or pushing others when activated. The visible label width is now uniform within the bar.
- Fixed a resizable composer regression: the top handle now correctly captures mouse/drag again with the same strategy used by other resize handles in the repo (`block_mouse_except_scroll` + `occlude`).
- Fixed a tab close button bug: the closing logic now recognizes both the tab marked by `active_agent_tab_key` and the tab currently shown by `active_view` as active, avoiding inconsistencies when closing the visible tab.
- Finished hardening tab interaction: the visible UI no longer ties open/close to the mutable `AgentSessionKey`, but to a stable `server_view` identity (`entity_id`) to prevent tabs that sometimes stopped responding to clicks.
- In the current implementation, `Tab::new(...)` also uses that stable `server_view` id to avoid remounts and stuck handlers when the `ConnectionView`'s internal session changes.
- Fixed a minimal but annoying case in tabs with a failed or still-loading session: the `x` button no longer gets disabled just because the tab doesn't have an `AgentSessionKey` yet.
- With that adjustment, a tab in `Loading` or `LoadError` can once again be closed using its `server_view`, even if the root thread hasn't been resolved yet to construct the logical key.
- The close tooltip was also aligned with that behavior: it now distinguishes between `generating`, `loading`, and normal close, instead of treating the keyless case as an unclosable tab.
- A test was added to cover closing an inactive tab without losing the current active thread.
- A point visual regression was added to reactivate an inactive tab with a real click on the rendered element.
- Verification: `cargo check -p agent_ui --lib` passed after these adjustments.
- Validation limitation: running the full `agent_ui` tests remains blocked in this environment by the `webrtc-sys/libwebrtc` link error.

## Orphan tab fix

- Identified a bug where tabs that failed before establishing a session (`key = None`) would remain permanently in `open_agent_tabs` with no possibility of automatic cleanup.
- Added `is_permanent_load_error()` in `ConnectionView` to distinguish permanent errors (`FailedToInstall`, `Exited`, `Other`) from actionable errors (`Unsupported`).
- Changed `cx.observe` to `cx.observe_in` in `external_thread` to have access to the `window` within the observation callback.
- Added auto-close logic: when a tab without an established key enters a permanent load error, it is automatically closed using `close_agent_tab_by_server_view_id`.
- Verification: `cargo check -p agent_ui` passed.

## Tab drag-to-reorder + overflow indicators

- Implemented tab reordering via drag & drop, following the `DraggedTab` pattern in `crates/workspace/src/pane.rs`.
- Created `DraggedAgentTab` struct with `Render` impl that shows a tab preview during the drag (a `ui::Tab` with the title).
- Added `reorder_agent_tab(from_index, to_index)` which reorders the `open_agent_tabs` vector, serializes, and notifies.
- Rewrote `render_agent_tab_strip` with `on_drag`, `drag_over::<DraggedAgentTab>`, and `on_drop` handlers per tab, including visual position indicators (left/right border depending on movement direction).
- Added a drop target at the end of the tab strip to allow moving tabs to the last position.
- Added `agent_tab_scroll_handle: ScrollHandle` to `AgentPanel` for horizontal scroll tracking in the tab bar.
- Implemented overflow indicators with fade gradients on the left and right edges of the tab strip, conditionally visible based on scroll position (`offset` and `max_offset` from `ScrollHandle`).
- The order of reordered tabs persists automatically via the existing `Vec<AgentSessionTab>` serialization.
- Verification: `cargo check -p agent_ui --tests` passed (only dead_code warnings).
- Validation limitation: `cargo test -p agent_ui` remains blocked by a link error related to the `ñ` character in the project path.

# 2026-03-14

## Inline review persistence when switching panel tabs

- Fixed the real issue within `AgentDiff`: the inline review stopped assuming a single active thread per workspace and switched to synchronizing all open threads from the panel, with explicit priority for the active tab only when there's a tie on the same buffer.
- Internal state migrated from singular `WorkspaceThread` to `WorkspaceThreads`, with `tracked_threads` reused by `session_id` to avoid losing subscriptions when resyncing ACP tabs.
- `reviewing_editors` stopped storing just `EditorState` and now preserves the `owner thread` of each inline editor, so a singleton editor remains associated with the thread that originated the visible diff.
- When another thread gains priority over the same buffer, `AgentDiff` updates the editor's `diff_hunk_controls` to rebind `Keep` and `Reject` to the new owner without clearing the inline diff.
- Editors with valid diffs from background tabs no longer disappear when switching the panel's active tab; they are preserved as long as they still represent real pending changes.
- Review cleanup stopped being global: `clear_reviewing_editors_for_workspace` now affects only the corresponding workspace, preventing valid inline diffs from other contexts from being erased.
- `Keep`, `Reject`, and `OpenAgentDiff` from an editor now resolve via `reviewing_thread(...)`, meaning against the owner thread of the visible diff, not against the panel's active tab.
- The scope of the change was deliberately kept limited to inline review within open files; the aggregate `Review Changes` view was not redesigned nor converted into a global cross-tab experience.
- Functional coverage was added for three cases: diff persistence when switching tabs in `agent_panel.rs`, owner thread reassignment when priority changes in `agent_diff.rs`, and correct routing of `Reject`/`OpenAgentDiff` to the owner thread also in `agent_diff.rs`.
- Verification: `cargo check -p agent_ui --lib` passed.
- Verification: `cargo check -p agent_ui --tests` passed.
- Validation limitation: running the test binary remains blocked in this environment by the native link problem with `webrtc_sys/libwebrtc`.

## Multi-agent inline review per file

- Building on the previous work, `AgentDiff` stopped modeling a single owner per buffer and now collects multiple `ReviewSource` entries per open file, preserving the current priority order: active thread first, then background threads.
- `update_reviewing_editors` switched to maintaining per-singleton-editor state: it saves the list of candidate sources, preserves the selected `session_id` if it still exists, and if it disappears, automatically falls back to the highest-priority source.
- The current inline editor contract was maintained: it still uses `temporary_diff_override`, but each editor now projects a single active `diff_handle` at a time based on the selected source.
- A dedicated helper for active diff reprojection was added. When switching the inline agent, the editor doesn't exit review mode: hunk controls are reinstalled, the `MultiBuffer`'s diff is updated, and the editor's visual state is preserved.
- The inline UI now shows the selected agent next to `Reject` and `Keep`. If there's more than one candidate for the same file, a `N agents` selector appears; if there's only one, the selector disappears and only the simple label remains.
- `Keep`, `Reject`, `KeepAll`, `RejectAll`, and `Review Changes` from the editor stopped resolving against an implicit owner and now always use the selected source/thread in that editor.
- The lifecycle was hardened: if a thread disappears, its source is removed; if it was the selected one, another valid one is chosen; and if an editor no longer has sources, `end_temporary_diff_override` is called, the inline addon is removed, and its internal state is cleaned up.
- Coverage was split between `agent_diff.rs` and `agent_panel.rs`: two threads on different files, two threads on the same file with inline selector, selector change with correct `Keep` and `Reject` routing, selection persistence when switching tabs, fallback when a thread disappears, and correct cleanup with `single_file_review = false` were all tested.
- To enable those integration tests without opening the normal API, limited test helpers were added in `agent_diff.rs` (`global_for_test`, `selected_review_thread_for_editor`, `select_review_source_for_editor`).
- Final verification: `cargo fmt --package agent_ui` passed.
- Final verification: `cargo check -p agent_ui --tests` passed.
- Note: the same preexisting warnings in `agent_panel.rs` (`unused variable` and `dead_code`) unrelated to this change remained.
- Validation limitation: full `cargo test -p agent_ui` remains blocked in this environment by the native link problem with `webrtc_sys/libwebrtc`.

## Agent selector moved to the review header

- Moved the source/agent selector from the inline hunk block to the editor's review top toolbar, alongside document-scope actions.
- The change was deliberately kept limited to the UI: the `AgentDiff` state model and current selection semantics didn't change, remaining per editor/document.
- The toolbar now shows the selected agent in a `Chip` and, if there's more than one available source for the file, adds the `N agents` dropdown in the same header.
- Inline blocks stopped rendering the agent chip and dropdown; only `Keep`, `Reject`, and hunk navigation remained there.
- With this, the UI is aligned with the real behavior: the selector changes the projected source for the entire document in review, while `Keep` and `Reject` continue operating per chunk.
- Scoped implementation in `crates/agent_ui/src/agent_diff.rs`, reusing the same existing `select_review_source(...)` action.
- Verification: `cargo check -p agent_ui --lib` passed.
- Validation limitation: `cargo test -p agent_ui test_single_file_review_preserves_selected_source_when_priority_changes --lib` couldn't complete in this environment due to the native link problem with `webrtc_sys/libwebrtc`.

## Identity, overlay, and label fixes in multiple tabs

- Hardened `AgentDiff`'s internal identity: the inline review stopped treating `session_id` as a global identity and switched to a composite key `{agent_type, session_id}` in `tracked_threads`, `review_sources`, selection preservation, and `Keep` / `Reject` routing.
- With this change, two different agents reusing the same `session_id` no longer step on each other within the file's inline review, and the selected source remains stable even when collisions between backends exist.
- The inline UI also gained distinguishable labels per source: when the thread has a useful title, it shows `Agent: Thread Title`; otherwise, it falls back to `Agent (xxxxxx)` using a short `session_id` suffix.
- The panel's tab bar stopped always showing only the agent name for sessions without a real title. It now uses the thread title when it exists and, if not, generates a distinguishable fallback with the agent name plus a short session suffix.
- Fixed the underlying active tab semantics when opening panel overlays: `History` and `Configuration` no longer cause the active tab to appear as background in the sidebar.
- To achieve this, an explicit helper was added that resolves the active ACP tab even when `active_view` is in an overlay, and `is_background_thread(...)` now depends on that persisted tab instead of depending only on `ActiveView::AgentThread`.
- `AgentDiff` was also aligned with that model: synchronization of open threads from `AgentPanel` now passes the real `AgentType` of the active thread, instead of letting the inline review infer identity only by session.
- Also fixed an inconsistency in the resizable composer: the `Maximize Message Editor` button now respects the same clamp as manual resize and preserves the minimum visible conversation content.
- The maximize fix was encapsulated in a common maximum allowed height helper, preventing the button and the drag from diverging again in the future.
- Regressions were added for three concrete points: `session_id` collision between agents in `agent_diff.rs`, correct foreground/background state when opening `History` or `Configuration` in `agent_panel.rs`, and distinguishable fallback labels for two tabs of the same agent.
- Verification: `cargo check -p agent_ui --lib` passed.
- Verification: `cargo check -p agent_ui --tests` passed.
- Validation limitation: the actual `agent_ui` test binary still can't link in this environment due to missing `webrtc_sys/livekit` symbols, so executable validation was blocked by the same preexisting native problem.

## Agent icons in chat tabs

- Implemented `tab_icon()` in `TextThreadEditor`, so chat tabs opened in `Pane` now render an icon in addition to the title.
- `TextThreadEditor` now stores `agent_icon` and `agent_icon_from_external_svg`, and `AgentPanel` injects that data when creating or reopening text threads.
- For text threads, the tab icon is resolved from the active global provider/model: if the provider exposes an external SVG, that asset is used; if it exposes an `IconName`, that built-in icon is used.
- An explicit fallback was added for the absence of a provider: text threads fall back to `IconName::ZedAgent`.
- The existing fallback for custom agents without SVG was maintained: `IconName::Sparkle`.
- The icon resolution for the `AgentPanel`'s internal tabs was not broken: that flow continues using `agent_tab_icon()` and `render_agent_tab_icon()`.
- No productive change was needed in `ConnectionView` as `Item`: the only `ThreadViewItem` that lives in `Pane` is under `#[cfg(test)]`, and `tab_icon()` was also aligned there for test coherence.
- A subsequent functional gap was also fixed: if the user changes the provider/model during a text thread, `TextThreadEditor::settings_changed()` resyncs the tab icon and emits a tab update.
- Verification: `cargo check -p agent_ui` passed.
- Verification: `cargo build -p agent_ui --lib` passed.
- Validation limitation: the actual visual verification of Claude / OpenAI / Gemini and the case without a configured provider remained pending manual UI testing.

## `agent tabs splitview` refactor phases 0 to 5

- Executed the paned refactor of `AgentPanel` following the `.PERSONAL/PLANS/Refactorización agent tabs splitview` plan, focused on replacing custom tabs with internal `Pane` + `PaneGroup` without yet opening agent chats in the central workspace.
- Phase 0: `ConnectionView` gained item/tab metadata (`item_tab_title`, `item_tab_tooltip_text`, `item_tab_icon`, `item_session_id`, `item_cwd`) and `AgentThreadItem` was promoted to a real `workspace::Item`, with `UpdateTab` on thread title change.
- Phase 1: `AgentPanel` incorporated `active_pane` and `center: PaneGroup`, created `new_agent_pane(...)`, exposed `pane()` for the `Panel` trait, and connected focus, zoom, and basic pane events without breaking overlays or `TextThread`.
- Phase 2: the main experience stopped depending on the custom tab strip; opening, reactivating, and closing chats switched to operating on real `Pane` items, the panel body switched to rendering `PaneGroup`, and the visible tab bar became governed by `Pane`.
- Phase 3: internal splitting was enabled with `move` semantics, not `clone`; explicit split actions were added to the panel, the active chat is moved to the new pane when appropriate, and focus/header continuity was fixed when relocating conversations.
- Phase 4: file drops as context stopped depending on the "active global thread"; the drop target was moved to `ConnectionView`, resolved per pane, activates the correct target chat, and explicitly filters `DraggedTab` of `AgentThreadItem` to avoid confusing tabs with context.
- Phase 5: real persistence of the internal `AgentPanel` layout was added, serializing and restoring `PaneGroup`, active pane, and active item per pane, with backward compatibility for workspaces that still had the old flat tab format.
- During the refactor, `History`, `Configuration`, `Uninitialized`, and `TextThread` were kept outside the paned system to reduce risk and avoid mixing special panel modes with paneable items yet.
- The legacy system didn't completely disappear in these phases: it remained as a compatibility/metadata layer for persistence and certain auxiliary flows, but stopped being the main source of truth for the visible chat.
- Incremental verification during the phases: `cargo fmt --package agent_ui` passed repeatedly and `cargo check -p agent_ui --features test-support` passed at the close of each implemented phase.
- Validation limitation: a final cleanup/full convergence pass of legacy code and a dedicated suite of visual interaction tests for restored split/drag/drop were not yet closed.

## Partial phase 7: active state consolidation and `AgentDiff`

- Opened a convergence phase to reduce fragility between multiple tabs, internal splitting, and `AgentDiff`, with the goal of leaving a single source of truth for the active ACP thread and the set of tracked threads in the panel.
- Eliminated direct `ConnectionView -> AgentDiff` writes: `ConnectionView` no longer calls `AgentDiff::set_active_thread(...)`, and that API now exists only for tests.
- `AgentPanel` reinforced pane-based active ACP resolution with helpers like `active_connection_view_for_current_surface(...)`, `active_agent_tab_key_even_in_overlay(...)`, and derivatives, so `History` / `Configuration` preserve the underlying ACP context without falling back to the old "global active thread."
- Better encapsulated access to `open_agent_tabs` through internal helpers (`agent_tabs`, `iter_agent_tabs`, `agent_tab_for_key`, `agent_tab_for_server_view_id`, etc.) and reduced direct reads in the main logic.
- Cleaned a safe portion of ACP dependencies on `ActiveView::AgentThread`: tab state updates, tab closing, and the tab strip now query the current paned surface instead of deciding from `ActiveView`.
- Architectural invariant tests for `AgentDiff` were added: tab closing correctly updates the tracked set, `History` / `Configuration` don't clear tracked threads or the underlying foreground, and `load()` recomposes the workspace's tracked/active state.
- Minimal test-only introspection was also added in `agent_diff.rs` to inspect tracked threads and active thread per workspace without coupling tests to rendered UI.
- Actual state at the close of this batch: the phase remained **partial**, not closed. Steps 1, 2, and 3 were effectively done; steps 4 and 5 were advanced but not complete.
- Explicit pending items: relevant uses of `ActiveView::AgentThread` as a pivot in parts of the panel still remain, tests for internal thread switching in `ConnectionView` and move/split between panes are missing, and full validation remains blocked by preexisting compilation errors in `agent_panel.rs` and old tests in `agent_diff.rs`.

## Top bar unification + `workspace-first` launcher

- Implemented the complete iteration of the `.PERSONAL/PLANS/plan-unificacion-barras-superiores-agente-workspace.md` plan at the code level, keeping the legacy `AgentPanel` but shifting the agent's main entry point toward a `workspace-first` experience.
- `workspace::Item` gained a declarative `allows_pane_navigation_history()` hook, `Pane` started respecting it for buttons and `GoBack` / `GoForward` actions, and `AgentThreadItem` implements it as `false`; with this, back/forward is blocked when the active item is an agent chat.
- A reusable global hook was added in `workspace` to extend the tab bar buttons of any `Pane`, and `agent_ui` uses it to render a global agent launcher in all workspace top bars.
- That global launcher now offers a compact menu with `Open Agent`, `New Agent Thread`, `New Text Thread`, `History`, and `Settings`, instead of depending on the side panel as the only entry point.
- New actions `OpenAgentWorkspace` and `OpenAgentPanel` were introduced to semantically separate "open/focus the agent as a workspace tab" from "open the legacy panel."
- The bottom-left program button stopped toggling the panel as its primary behavior: it now dispatches `OpenAgentWorkspace`, meaning it opens/focuses an agent tab in the active workspace.
- To not lose clear access to the legacy side panel, the bottom-left button's context menu now exposes `Open Agent Panel` using a minimal new extension in the `PanelButtons` / `dock` API.
- `AgentPanel` gained explicit helpers for reusing real workspace tabs (`open_or_focus_workspace_agent_thread`, `open_active_agent_thread_in_workspace`, `open_active_text_thread_in_workspace`) without duplicating `ConnectionView` ownership.
- The actual opening of ACP chats in the workspace no longer depends on reconstructing another parallel model: when a corresponding `ConnectionView` / `AgentThreadItem` exists, it's reused; if it doesn't exist, it's inserted as a real item in the active pane.
- To cover async flows where the thread doesn't exist yet when the action is dispatched, `AgentPanel` maintains a `pending_workspace_agent_tab_opens` counter; the next created `ConnectionView` is automatically promoted to the workspace as soon as it's ready.
- The main agent entry points were rerouted to use this `workspace-first` semantic: `NewThread`, `NewNativeAgentThreadFromSummary`, `NewExternalAgentThread`, `open_thread(...)`, and `new_agent_thread_with_external_source_prompt(...)`.
- `NewTextThread` was also aligned with this direction: if the `TextThreadEditor` already exists in the workspace, it's reused; if not, it's added as a real item in the active pane.
- `Workspace -> AgentPanel` resync was added: when the workspace's active item changes (`Workspace::Event::ActiveItemChanged`), the panel now updates its internal foreground from the active item if it's an `AgentThreadItem` or `TextThreadEditor`.
- With that resync, `AgentDiff`, history, overlays, and other flows that still read from `AgentPanel` don't end up pointing at a stale thread when the user navigates from real workspace tabs.
- In the `AgentPanel`, the visual unification initiated earlier was completed: in single-pane mode, the duplicate top toolbar is hidden and redundant controls (`+`, `...`, split, zoom) live in the integrated pane's tab bar.
- The panel toolbar cleanup was deliberately kept conservative: visible duplication was reduced, but contextual panel controls were preserved and the legacy panel was not removed.
- Verification: `cargo check -p workspace -p agent_ui` passed after closing the implementation.
- Verification: `cargo test -p workspace test_pane_navigation_buttons_respect_active_item_policy --lib` passed and covers pane navigation blocking when the active item doesn't allow it.
- Validation limitation: running a scoped `agent_ui` test was blocked by a native environment link error (`webrtc_sys/livekit_ffi`), not by compilation errors in the change.
- Validation limitation: the full manual UX pass from the plan (`History`, `AgentPanel` internal split, drag/drop, `AgentDiff`, external entry points, and final visual behavior) remained pending.
