$version: "2"

namespace common

// ItemSeries CRUD — stage 4a of docs/recurring-events-virtual-occurrences-rough-plan.md's
// staged breakdown (as EventSeries, Event-only). Renamed EventSeries -> ItemSeries and
// gained a required itemType field at stage 7b, once the storage/domain layer (stage 7a)
// already supported Task-typed series. Scoped under /projects/{projectId}/series, no
// userId path segment — mirrors project.smithy's ListProjectMembers/AttachTeamToProject
// precedent, where the acting user comes from the AuthUser extracted from the bearer
// token, not a path parameter.
//
// name/recurrence/anchorDate/itemType are required on both Create and Update
// (full-replace, no partial-update semantics — matches UpdateProject's always-required
// `name`). itemType has no server-side default: every caller must be explicit about
// whether a series materializes Task or Event occurrences. description/eventType are
// optional, direct-overwrite fields (Update always round-trips them; omitting one clears
// it) — same convention Item's own optional fields (dueDate, eventType, etc.) already
// follow.
//
// DeleteItemSeries (added 2026-08-15) resolves the deferred question above as an orphan,
// not a cascade: it deletes the item_series row and all its item_occurrences rows, but
// never touches the items table. Every already-materialized occurrence survives as a
// plain standalone item — same treatment `unlink_source_event_tasks` already gives a
// deleted Event's linked tasks (CLAUDE.md's Events section), chosen for consistency with
// that precedent over the structural-children cascade `delete_item`/`delete_team_item`
// use, since a materialized occurrence is a full standalone item with its own
// completion/points history, not a structural child of the series. Gated by project
// membership, matching Create/Update/List above.
structure ItemSeriesSummary {
    @required
    seriesId: String

    @required
    projectId: String

    @required
    name: String

    description: String

    eventType: String

    @required
    recurrence: String

    @required
    anchorDate: Timestamp

    @required
    itemType: ItemType

    basis: String

    assignedToUserId: String

    rotationUserIds: StringList

    points: Integer

    priority: Integer
}

list ItemSeriesList {
    member: ItemSeriesSummary
}

// docs/assignment-rotation-plan.md's rotating-assignee feature: `assignedToUserId` and
// `rotationUserIds` are mutually exclusive per series (enforced service-side, not here —
// Smithy has no clean "exactly one of" constraint), and stay present on the wire
// simultaneously so a client always sees which mode is active by which one is populated.
list StringList {
    member: String
}

@http(method: "POST", uri: "/projects/{projectId}/series")
operation CreateItemSeries {
    input := {
        @required
        @httpLabel
        projectId: String

        @required
        @notProperty
        name: String

        @notProperty
        description: String

        @notProperty
        eventType: String

        @required
        @notProperty
        recurrence: String

        @required
        @notProperty
        anchorDate: Timestamp

        @required
        @notProperty
        itemType: ItemType

        @notProperty
        basis: String

        @notProperty
        assignedToUserId: String

        @notProperty
        rotationUserIds: StringList

        @notProperty
        points: Integer

        @notProperty
        priority: Integer

        /// The caller's timezone offset in minutes (JS `getTimezoneOffset()` convention:
        /// positive for zones behind UTC). The server snaps `anchorDate` onto the
        /// recurrence's schedule judged by this local day ("is this a 2nd Sunday?").
        /// Optional: when omitted, the caller's stored profile timezone is used, then UTC.
        @notProperty
        timezoneOffsetMinutes: Integer
    }

    output := {
        @required
        @notProperty
        seriesId: String
    }

    errors: [
        PeoplesRepublicOfListsError
    ]
}

@readonly
@http(method: "GET", uri: "/projects/{projectId}/series/{seriesId}")
operation GetItemSeries {
    input := {
        @required
        @httpLabel
        projectId: String

        @required
        @httpLabel
        @notProperty
        seriesId: String
    }

    output := {
        @required
        @notProperty
        seriesId: String

        @required
        @notProperty
        projectId: String

        @required
        @notProperty
        name: String

        @notProperty
        description: String

        @notProperty
        eventType: String

        @required
        @notProperty
        recurrence: String

        @required
        @notProperty
        anchorDate: Timestamp

        @required
        @notProperty
        itemType: ItemType

        @notProperty
        basis: String

        @notProperty
        assignedToUserId: String

        @notProperty
        rotationUserIds: StringList

        @notProperty
        points: Integer

        @notProperty
        priority: Integer
    }

    errors: [
        PeoplesRepublicOfListsError
    ]
}

@idempotent
@http(method: "PUT", uri: "/projects/{projectId}/series/{seriesId}")
operation UpdateItemSeries {
    input := {
        @required
        @httpLabel
        projectId: String

        @required
        @httpLabel
        @notProperty
        seriesId: String

        @required
        @notProperty
        name: String

        @notProperty
        description: String

        @notProperty
        eventType: String

        @required
        @notProperty
        recurrence: String

        @required
        @notProperty
        anchorDate: Timestamp

        @required
        @notProperty
        itemType: ItemType

        @notProperty
        basis: String

        @notProperty
        assignedToUserId: String

        @notProperty
        rotationUserIds: StringList

        @notProperty
        points: Integer

        @notProperty
        priority: Integer

        /// The caller's timezone offset in minutes (JS `getTimezoneOffset()` convention:
        /// positive for zones behind UTC). The server snaps `anchorDate` onto the
        /// recurrence's schedule judged by this local day ("is this a 2nd Sunday?").
        /// Optional: when omitted, the caller's stored profile timezone is used, then UTC.
        @notProperty
        timezoneOffsetMinutes: Integer
    }

    output := {}

    errors: [
        PeoplesRepublicOfListsError
    ]
}

@idempotent
@http(method: "DELETE", uri: "/projects/{projectId}/series/{seriesId}")
operation DeleteItemSeries {
    input := {
        @required
        @httpLabel
        projectId: String

        @required
        @httpLabel
        @notProperty
        seriesId: String
    }

    output := {}

    errors: [
        PeoplesRepublicOfListsError
    ]
}

@readonly
@http(method: "GET", uri: "/projects/{projectId}/series")
operation ListItemSeriesForProject {
    input := {
        @required
        @httpLabel
        projectId: String
    }

    output := {
        @required
        @notProperty
        series: ItemSeriesList
    }

    errors: [
        PeoplesRepublicOfListsError
    ]
}

// Series sub-items — the `item_series_children` definition rows a Task series owns. A
// sub-item is lead-time preparation work for every occurrence of its series ("book venue,
// 30 days before"), authored once on the series and fanned out onto each cycle; it is not an
// item and has no id in the `items` table until something materializes it.
//
// Scoped under the series that owns them, mirroring comment.smithy's
// /projects/{projectId}/items/{itemId}/comments shape — a definition belongs to exactly one
// series and is reachable only through it, so every operation below resolves the series first
// and 404s a childId that belongs to a different one. Gated by project membership, the same
// authority level as Create/UpdateItemSeries above: a definition is project-scoped content
// like a template, not a role/points action.
//
// Task-only: sub-items are structural children of a materialized occurrence, and an Event
// item can never have children (`Item::validate`), so Create/Update reject a non-Task series.
// Delete deliberately does not, so a legacy Event-typed series that acquired definitions
// before that guard landed stays cleanable.
//
// `daysBefore` is non-negative here and everywhere else a "days before due" number is
// presented (CLAUDE.md's Recurrence section) — it is negated into `dueOffsetDays` only at
// materialization, which is what keeps `Item::validate`'s "due offset days cannot be
// positive" rule satisfied by construction.
//
// No `sortOrder` on the wire: it is an append counter maintained server-side, not an authored
// field, and ListItemSeriesChildren already returns definitions in it. There is also no
// GetItemSeriesChild — a series' definition set is small and always read whole, so List is
// the only read shape any caller has wanted.
structure ItemSeriesChildSummary {
    @required
    childId: String

    @required
    seriesId: String

    @required
    name: String

    description: String

    @required
    daysBefore: Integer

    priority: Integer
}

list ItemSeriesChildList {
    member: ItemSeriesChildSummary
}

@readonly
@http(method: "GET", uri: "/projects/{projectId}/series/{seriesId}/children")
operation ListItemSeriesChildren {
    input := {
        @required
        @httpLabel
        projectId: String

        @required
        @httpLabel
        @notProperty
        seriesId: String
    }

    output := {
        @required
        @notProperty
        children: ItemSeriesChildList
    }

    errors: [
        PeoplesRepublicOfListsError
    ]
}

@http(method: "POST", uri: "/projects/{projectId}/series/{seriesId}/children")
operation CreateItemSeriesChild {
    input := {
        @required
        @httpLabel
        projectId: String

        @required
        @httpLabel
        @notProperty
        seriesId: String

        @required
        @notProperty
        name: String

        @notProperty
        description: String

        @required
        @notProperty
        daysBefore: Integer

        @notProperty
        priority: Integer
    }

    output := {
        @required
        @notProperty
        childId: String
    }

    errors: [
        PeoplesRepublicOfListsError
    ]
}

// Full replace of the authored fields, matching UpdateItemSeries' own convention — omitting
// description/priority clears them rather than preserving what's stored. Editing a definition
// never rewrites already-materialized sub-items of past cycles: those are plain items by then.
@idempotent
@http(method: "PUT", uri: "/projects/{projectId}/series/{seriesId}/children/{childId}")
operation UpdateItemSeriesChild {
    input := {
        @required
        @httpLabel
        projectId: String

        @required
        @httpLabel
        @notProperty
        seriesId: String

        @required
        @httpLabel
        @notProperty
        childId: String

        @required
        @notProperty
        name: String

        @notProperty
        description: String

        @required
        @notProperty
        daysBefore: Integer

        @notProperty
        priority: Integer
    }

    output := {}

    errors: [
        PeoplesRepublicOfListsError
    ]
}

// Orphan, not cascade — the same treatment DeleteItemSeries gives a materialized occurrence:
// this drops the definition and its `series_child_occurrences` records, but an already-
// materialized sub-item survives as a plain child of the occurrence it was created under.
@idempotent
@http(method: "DELETE", uri: "/projects/{projectId}/series/{seriesId}/children/{childId}")
operation DeleteItemSeriesChild {
    input := {
        @required
        @httpLabel
        projectId: String

        @required
        @httpLabel
        @notProperty
        seriesId: String

        @required
        @httpLabel
        @notProperty
        childId: String
    }

    output := {}

    errors: [
        PeoplesRepublicOfListsError
    ]
}
