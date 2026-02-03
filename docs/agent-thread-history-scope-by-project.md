# Agent thread history: scope by project (cwd)

This document describes a small, upstream-friendly change that scopes **native agent** thread history to the current project/worktree, instead of loading and showing *all* threads across all projects.

## Motivation

When users work across many projects, loading the agent thread history globally:

- **Slows down** opening the Agent panel (more rows to fetch/sort/render).
- **Increases memory usage** (history list holds all sessions).
- **Pollutes UX** (irrelevant threads appear when you switch projects).

The ACP API already includes `AgentSessionListRequest.cwd`, so project scoping is an intended capability — it just wasn’t wired through for the native agent.

## Design (two phases)

### Phase 1 — Correctness: request + filtering

- **UI sends cwd** with history listing requests.
- **Native session list respects cwd** and filters results accordingly.

Result: the history UI shows only sessions for the current project.

### Phase 2 — Performance: don’t keep other projects in memory

To avoid keeping unrelated history in memory, the history component keeps only the **current** cwd’s sessions. When cwd changes, it refreshes and replaces the in-memory list.

Result: switching projects does not retain other projects’ session lists in memory.

Note: this intentionally does **not** implement multi-cwd “bucket caching” (LRU, etc.). That can be a follow-up if desired, but the default goal here is to keep memory bounded to the active project.

## Implementation overview

### 1) Persist `cwd` in the native threads DB

Native threads are stored in `threads.db` via the `threads` table. We add a nullable `cwd` column and fill it on save.

- **Schema change**: add `cwd TEXT` to `threads`.
- **Migration**: run `ALTER TABLE threads ADD COLUMN cwd TEXT` on startup, ignoring “already exists” errors.
- **Write**: store `DbThread.cwd` as a string in `threads.cwd`.
- **Read**: load `cwd` into `DbThreadMetadata.cwd`.

### 2) Populate `DbThread.cwd` from the project

When serializing a running thread to persist it, we set:

- `DbThread.cwd = Project::active_project_directory(cx)` (absolute path)

This is a stable “project root” signal for scoping the history list.

### 3) Filter native session list by request.cwd

`NativeAgentSessionList::list_sessions(request, ...)` filters:

- If `request.cwd` is `None`: return all sessions.
- If `request.cwd` is `Some(path)`: return only sessions whose stored cwd matches exactly.

It also sets `AgentSessionInfo.cwd` so UIs can display and debug filtering behavior.

### 4) UI history requests include cwd

`AcpThreadHistory` now tracks a `cwd_filter: Option<PathBuf>`, and includes it in:

- `AgentSessionListRequest { cwd: cwd_filter.clone(), ... }`

`AcpThreadView::new` sets the filter to the current project’s active directory.

## Files changed (minimal upstream PR set)

### Native DB / agent

- `crates/agent/src/db.rs`
  - Add `cwd` fields to `DbThread` and `DbThreadMetadata`.
  - Add `cwd` column to schema + migration.
  - Include `cwd` in insert and select.
- `crates/agent/src/thread.rs`
  - Set `DbThread.cwd` from `Project::active_project_directory(cx)` in `to_db`.
- `crates/agent/src/agent.rs`
  - `NativeAgentSessionList::list_sessions` respects `AgentSessionListRequest.cwd`.
  - `to_session_info` propagates `cwd`.

### UI

- `crates/agent_ui/src/acp/thread_history.rs`
  - Add `cwd_filter` and include it in list requests.
  - Keep only current cwd’s sessions in memory by replacing the list on refresh.
- `crates/agent_ui/src/acp/thread_view.rs`
  - Set the initial cwd filter based on the current project/worktree.

## Compatibility notes

- External agents may ignore `cwd`. This change only makes the native agent comply with the existing field.
- Existing DBs are migrated in-place (adds a nullable column).
- Old serialized thread JSON remains compatible because new `cwd` fields are `#[serde(default)]`.

## Recommended upstream strategy (because your branch is large)

If your current branch contains many unrelated changes (e.g., cluster/subagent features), upstream review will be hard.

Best approach:

1. Create a clean branch on top of the upstream base.
2. Apply only the minimal file set listed above.
3. Keep the PR description focused on: **“Scope native agent history by project (cwd)”**.
4. Leave any “LRU/multi-cwd caching” as a follow-up issue — by default we intentionally **do not** keep other projects’ history in memory.

## Testing ideas (optional)

- Create threads in two different project roots, verify:
  - Opening history in project A shows only A threads.
  - Switching to project B refreshes and shows only B threads.
  - Switching back to A reloads A threads (no global accumulation).

