# CLAUDE.md (mcp-server/)

Guidance for working on the MCP server. See the root `CLAUDE.md` for the overall architecture this wraps.

## MCP Server (`mcp-server/`)

A Claude Code MCP server wrapping the todo API. Registered at `~/todo/.mcp.json` — picked up automatically when Claude Code opens this directory.

**Build:**
```sh
cd mcp-server && npm install && npm run build
```
Output lands in `mcp-server/dist/index.js`. Must be built before the MCP server works.

**Auth — how to get `TODO_API_TOKEN`:**

The MCP server authenticates with a long-lived JWT, minted by `/auth/token`. This now works directly in either auth mode — no more temporarily flipping `TODO_AUTH_MODE` to `internal` to mint one.

1. Log in through the browser: `https://todo.lapinel-fam.club/auth/google` in `internal` mode, or just load the site in `caddy` mode (caddy-security's own Google OAuth portal handles it)
2. With the session established, visit `https://todo.lapinel-fam.club/auth/token` in the same browser
3. Copy the `token` value from the JSON response
4. Paste it into `.mcp.json` as `TODO_API_TOKEN` — the token is valid for 365 days

**`.mcp.json` config** (token is loaded from `.env`, which is gitignored):
```json
{
  "mcpServers": {
    "todo": {
      "command": "bash",
      "args": ["-c", "set -a; source /home/whlapinel/todo/.env; set +a; exec node /home/whlapinel/todo/mcp-server/dist/index.js"]
    }
  }
}
```

**`.env` file** (gitignored — create at project root):
```
TODO_API_URL=https://todo.lapinel-fam.club
TODO_API_TOKEN=<paste JWT here>
```

**Project tools** (see `docs/project-abstraction-plan.md`, stage B7): `list_projects`/`create_project`/`get_project`/`update_project`/`delete_project`/`list_project_members`/`set_project_member_role`/`attach_team_to_project`/`detach_team_from_project`, mirroring `prl projects`' shape. `list_items`/`get_item`/`create_item`/`update_item`/`delete_item` have a `projectId` parameter, **required** as of Stage C3 (`projectId` is in each tool's JSON-Schema `required` list in `mcp-server/src/index.ts`) — those five route exclusively through the `ProjectItem` operations now, mirroring `prl items`' own `--project` (see `todo-cli/CLAUDE.md`). `list_items_due`/`list_assigned_items` have no `projectId` variant, same reasoning as `prl items due`/`assigned`. `create_item`/`update_item`'s `assignedToUserId`/`points` are plain optional parameters now (no longer conditionally required on `projectId`, since `projectId` is unconditionally required for everything else on those tools).

A separate, older set of tools — `list_team_items`/`get_team_item`/`create_team_item`/`update_team_item`/`delete_team_item` — used to exist here and call `/teams/:teamId/items...` REST paths; that route was never re-wired to anything after `TeamItem`'s Smithy surface was removed in Stage C3, so every call from those five 404ed against the live server (evidently missed when Stage B7 "repoint[ed] item tools at `ProjectItem`" — only the personal-item-shaped tools were repointed, not this team-item-shaped set). Removed rather than repointed, since the `list_items`/`get_item`/`create_item`/`update_item`/`delete_item` family above already covers team-backed projects via `projectId`.

`create_item`/`update_item`'s `daysBeforeDue` parameter (renamed 2026-08-28 from `dueOffsetDays`, see root CLAUDE.md's Recurrence section) is non-negative-only — `toDueOffsetDays` throws if the caller passes a negative number, and otherwise negates it into the `dueOffsetDays` field the API itself still expects (that field's own negative-before/positive-after sign convention is unchanged; the server now just rejects a positive value outright). This is a client-side presentation convenience only, matching the web UI's and `prl`'s own sign flip — a tool response (`get_item`/`list_items`) still returns the raw, signed `dueOffsetDays` from the server, not negated back to `daysBeforeDue`.

`create_item`/`update_item`/`create_item_series`/`update_item_series`'s `priority` parameter (root CLAUDE.md's Priority section) is a plain passthrough number, 1–4 — unlike `points`/`assignedToUserId`, it needs no team-backed-project caveat in its description, since the server enforces no such restriction on it.

**A parameter that doesn't apply to the item's kind now fails the call** rather than being silently dropped (root CLAUDE.md's Cross-kind fields at the boundary, Stage 7 of `docs/archived/typed-item-params-plan.md`). `points` or `priority` on an `EVENT`, `eventType` on a `TASK`, a date on a `SIMPLE`: each comes back as an error naming the parameter and the kind, which is a strictly better outcome for a model client than a success response that quietly kept half the request. Nothing in this server needs a change for that — it already sends only what the caller supplied — but tool descriptions that describe a parameter as merely "only meaningful on ..." are now understating it.

One parameter is exempt and must stay so: `complete` is in `update_item`'s `required` list, so a model renaming an Event has no way not to send it. The server accepts `complete: false` on any kind and rejects only `complete: true` on a non-Task. Do not make `complete` optional here without checking that exemption still holds on the server side.

**`create_item_series`/`update_item_series` build the anchor themselves** (`seriesAnchor`), rather than through `toEpochSecs` like every other date: a bare `YYYY-MM-DD` becomes this machine's local 23:59:59 (TASK) or 00:00 (EVENT), matching the web form, where `new Date("YYYY-MM-DD")` would give UTC midnight, the previous local day behind UTC. They also send `timezoneOffsetMinutes`, taken from the anchor's own date rather than today, because the server snaps the anchor onto the recurrence by local day using that one fixed offset. Same reasoning as `prl`'s `parse_series_anchor`/`tz_offset_minutes_at` (todo-cli/CLAUDE.md). An unparseable anchor is a tool error, not a `NaN` sent to the server.

**Series sub-item tools**: `list_item_series_children`/`create_item_series_child`/`update_item_series_child`/`delete_item_series_child` cover the `item_series_children` definition rows a Task series owns — lead-time preparation work fanned out onto every occurrence ("book venue, 30 days before"). `daysBefore` is non-negative and passed through as-is, unlike `create_item`'s `daysBeforeDue`: the API's own `daysBefore` field is already the non-negative "days before" number, so there is no sign flip to do here — the server negates it into `dueOffsetDays` only at materialization. There is no `get_item_series_child` tool, matching the API: a series' definition set is small and always read whole.
