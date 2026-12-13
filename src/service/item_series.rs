use crate::domain::item::{Item, ItemKind, Schedule, TeamAssignment};
use crate::domain::item_series::{
    ItemOccurrence, ItemSeries, ItemSeriesChild, SeriesChildOccurrence,
};
use crate::domain::recurrence;
use crate::service::error::ItemError;
use crate::service::item_input::{NewEvent, NewItem, NewItemKind, NewTask, TaskAnchor};
use crate::service::project_items;
use crate::service::projects::{
    require_project_admin, require_project_member, resolve_project_assignee,
};
use crate::storage::sqlite::{
    ItemDependencyRepo, ItemRepo, ItemSeriesRepo, ProjectRepo, ReminderRepo, TeamRepo, UserRepo,
};
use chrono::{DateTime, Duration, Utc};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Stage 3 of docs/recurring-events-virtual-occurrences-rough-plan.md's staged
/// breakdown. Returns the already-materialized `Item` for `(series_id,
/// occurrence_date)` if one exists, otherwise creates it (via the existing
/// `project_items::create_project_item` — not a hand-rolled personal/team dispatch
/// of its own) and records the mapping so future calls hit the cache-read branch.
/// This is what a caller resolving a virtual occurrence into something addressable
/// (a detail page, an edit, a `sourceEventId` link) calls into; it does not run on
/// every read of a series, only when a specific occurrence is actually touched.
///
/// This does **not** create the occurrence's sub-items. A series' sub-item definitions
/// (`ItemSeriesChild`) each materialize on their own, through
/// `get_or_materialize_child_occurrence` below, precisely because they must be visible at
/// their own lead time rather than appearing only once the parent is touched. The
/// `template_item_id` link that used to copy children from an `ItemType::Template` here was
/// removed outright when sub-items landed — it fired at materialization time, which is far too
/// late for lead-time preparation work, and bound a series' children to a project-library
/// artifact that could be edited or deleted out from under it.
pub async fn get_or_materialize_occurrence(
    repo: &Arc<dyn ItemRepo>,
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    reminders: &Arc<dyn ReminderRepo>,
    requester_user_id: &str,
    series_id: &str,
    occurrence_date: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Result<Item, ItemError> {
    let series = series_repo.get_series(series_id).await?;
    let existing = series_repo
        .get_occurrence(series_id, occurrence_date)
        .await?;

    // `record_materialized_occurrence`'s upsert unconditionally clears `is_exdate` when it
    // writes an `item_id` (`src/storage/sqlite/item_series.rs`) — without this guard, calling
    // this function on a skipped occurrence would silently un-skip it as a side effect of
    // materializing, bypassing `unskip_occurrence`'s cursor-safety rule entirely (only the
    // series' current cursor date can be unskipped for a Task series, with a proper
    // cursor-retreat). Every caller must unskip first if it wants to reinstate a skipped
    // occurrence. See docs/issues_and_features.md.
    if existing.as_ref().is_some_and(|o| o.is_exdate) {
        return Err(ItemError::Invalid(
            "cannot materialize a skipped occurrence".to_string(),
        ));
    }

    if let Some(occurrence) = existing
        && let Some(item_id) = occurrence.item_id
    {
        return project_items::get_project_item(
            repo,
            projects,
            teams,
            &series.project_id,
            requester_user_id,
            &item_id,
        )
        .await;
    }
    // Only ever Some on a Task-typed series on a team-backed project —
    // resolve_series_assignment already enforced that at create/update time, so this
    // is a plain resolve, not a re-validation. Fixed assignee or rotation member,
    // whichever the series is set up for (docs/assignment-rotation-plan.md, Stage 2).
    let occurrence_assignee =
        resolve_occurrence_assignee(series_repo, &series, occurrence_date, tz_offset_minutes)
            .await?;
    // A Task series always materializes onto due_date; an Event series always
    // materializes onto scheduled_date — see ItemSeries::basis's doc comment for why this
    // is no longer a basis-driven choice (a Task series briefly had a scheduled-date
    // option too, retired 2026-09-05).
    let schedule = if series.item_type == ItemKind::Task {
        Schedule {
            due_date: Some(occurrence_date),
            has_due_time: true,
            ..Default::default()
        }
    } else {
        Schedule {
            scheduled_date: Some(occurrence_date),
            has_scheduled_time: true,
            ..Default::default()
        }
    };
    // The kind comes from the series rather than from this call site, which is what makes this
    // (with `import`) the shape the wire boundary will need in Stage 7 of
    // docs/archived/typed-item-params-plan.md. `ItemSeries::item_type` is restricted to Task/Event and
    // immutable after creation, so the two arms below are exhaustive in practice; a third kind
    // would be a series this module cannot materialize at all, which is what the `Err` says.
    //
    // Each arm carries only what its kind can hold, and every field that disappears was
    // already being dropped by `item_input::build_item_type` one layer down —
    // `resolve_series_assignment`
    // and `validate_series_priority` reject assignment/points/priority on an Event series at
    // the input boundary, so those are structurally `None` here, and `validate_series_event_type`
    // has rejected `event_type` on *any* series since 2026-08-15 (a legacy Event-typed row
    // predating that is the only way it is still `Some`, and the Event arm still carries it).
    let kind = match series.item_type {
        ItemKind::Task => NewItemKind::Task(NewTask {
            schedule,
            priority: series.priority,
            assignment: TeamAssignment {
                assigned_to_user_id: occurrence_assignee,
                points: series.points,
            },
            series_id: Some(series.id.clone()),
            ..Default::default()
        }),
        ItemKind::Event => NewItemKind::Event(NewEvent {
            schedule,
            event_type: series.event_type.clone(),
            due_offset_days: None,
            series_id: Some(series.id.clone()),
        }),
        other => {
            return Err(ItemError::Invalid(format!(
                "cannot materialize an occurrence of a {other:?} series"
            )));
        }
    };
    let item_id = project_items::create_project_item(
        repo,
        projects,
        teams,
        reminders,
        requester_user_id,
        NewItem {
            project_id: series.project_id.clone(),
            name: series.name.clone(),
            description: series.description.clone(),
            timezone_offset_minutes: None,
            kind,
        },
    )
    .await?;

    series_repo
        .record_materialized_occurrence(series_id, occurrence_date, &item_id)
        .await?;

    project_items::get_project_item_unchecked(repo, &series.project_id, &item_id).await
}

/// The due date a sub-item lands on for one parent cycle — `days_before` days before the
/// parent occurrence's own date, clamped to end-of-day in the viewer's timezone.
///
/// Calls `recurrence::apply_end_of_day` directly rather than `Item::deadline_from_offset`,
/// which is the same arithmetic but is only reachable through an `Item` that already carries
/// the offset — at fan-out time no item exists yet, and fabricating one just to call a method
/// on it would be worse than sharing the primitive underneath. Once the sub-item *is*
/// materialized it carries `due_offset_days: -days_before`, so `deadline_from_offset` on it
/// reproduces exactly this value.
pub fn child_occurrence_date(
    parent_occurrence_date: DateTime<Utc>,
    days_before: i32,
    tz_offset_minutes: i32,
) -> DateTime<Utc> {
    recurrence::apply_end_of_day(
        parent_occurrence_date - Duration::days(days_before as i64),
        tz_offset_minutes,
    )
}

/// The sub-item counterpart of `get_or_materialize_occurrence` — returns the already-
/// materialized `Item` for `(child_id, occurrence_date)` if there is one, otherwise creates it.
/// `occurrence_date` is the *parent series' cycle date*, never the sub-item's own due date (see
/// `SeriesChildOccurrence`'s doc comment for why that is the stable identity).
///
/// Simpler than its parent counterpart in one respect: sub-items have no Skip, so there is no
/// exdate rejection guard to carry, and no `mark_child_exdate`/unskip counterpart anywhere.
/// More complex in another: a materialized sub-item is a **structural child** of the parent
/// occurrence's item (decision 3 of the plan), so materializing one materializes the parent
/// first. That cost was accepted deliberately — it buys `sync_offset_children`,
/// `has_incomplete_children`, and the existing nested rendering rather than reimplementing all
/// three — and is coherent because completing the parent occurrence materializes it anyway.
/// The invariant it produces is load-bearing for rendering: a still-virtual parent occurrence
/// can only ever have still-virtual sub-items.
///
/// The created item deliberately does **not** get `series_id` set. That field means "this item
/// *is* an occurrence of that series" (it is what `find_occurrence_by_item_id`'s completion/
/// uncompletion/delete gates key off); a sub-item is a child of an occurrence, not an occurrence,
/// and its own settlement rules are the ordinary parent/child ones. Its link back to the series
/// runs through `series_child_occurrences` instead.
pub async fn get_or_materialize_child_occurrence(
    repo: &Arc<dyn ItemRepo>,
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    reminders: &Arc<dyn ReminderRepo>,
    requester_user_id: &str,
    child_id: &str,
    occurrence_date: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Result<Item, ItemError> {
    let child = series_repo.get_series_child(child_id).await?;
    let series = series_repo.get_series(&child.series_id).await?;

    if let Some(existing) = series_repo
        .get_child_occurrence(child_id, occurrence_date)
        .await?
    {
        return project_items::get_project_item(
            repo,
            projects,
            teams,
            &series.project_id,
            requester_user_id,
            &existing.item_id,
        )
        .await;
    }

    // An Event can never have children (`Item::validate`), and `create_project_item` would
    // reject the nesting outright — but rejecting here names the actual problem instead of
    // surfacing a generic parent/child error, and it stops the parent occurrence from being
    // materialized as a side effect of a request that was always going to fail.
    if series.item_type != ItemKind::Task {
        return Err(ItemError::Invalid(
            "only a task series can have sub-items".to_string(),
        ));
    }

    let parent = get_or_materialize_occurrence(
        repo,
        projects,
        teams,
        series_repo,
        reminders,
        requester_user_id,
        &series.id,
        occurrence_date,
        tz_offset_minutes,
    )
    .await?;

    // `due_offset_days` (negated, so `Item::validate`'s "cannot be positive" rule holds by
    // construction) is the only date input, with no explicit `due_date` alongside it — exactly
    // what `create_project_task_series_occurrence_child_form` already passes when someone adds
    // a sub-item to an occurrence by hand. `create_item` owns the resulting `due_date`: for any
    // `is_offset_driven()` item it recomputes it from `resolve_offset_anchor`, so passing one
    // here would be overwritten regardless.
    //
    // **Known gap, inherited rather than introduced.** That anchor is `item_anchor` — the
    // top-level ancestor's `due_date`, never its `scheduled_date`. A scheduled-basis series
    // (the default) materializes its occurrence onto `scheduled_date`, so the ancestor has no
    // anchor and the sub-item is created with `due_date: None`. Visibility before
    // materialization is unaffected — `fan_out_child_occurrences` computes the lead-time date
    // from the definition and the cycle date with no item involved — but a sub-item that has
    // been materialized on a scheduled-basis series currently lands undated, and so sorts last
    // and drops off the calendars. The same is already true of every hand-added sub-item on
    // such an occurrence today. Closing it means changing shared behavior (what `item_anchor`
    // reads, or what basis a series with sub-items materializes onto), which is deliberately
    // not decided here.
    let item_id = project_items::create_project_item(
        repo,
        projects,
        teams,
        reminders,
        requester_user_id,
        NewItem {
            project_id: series.project_id.clone(),
            name: child.name.clone(),
            description: child.description.clone(),
            timezone_offset_minutes: Some(tz_offset_minutes),
            kind: NewItemKind::Task(NewTask {
                anchor: TaskAnchor::Parent(parent.id.clone()),
                due_offset_days: Some(-child.days_before),
                priority: child.priority,
                ..Default::default()
            }),
        },
    )
    .await?;

    series_repo
        .record_materialized_child_occurrence(child_id, occurrence_date, &item_id)
        .await?;

    project_items::get_project_item_unchecked(repo, &series.project_id, &item_id).await
}

/// Marks `occurrence_date` as skipped (the EXDATE-equivalent) for `series_id`. Historically
/// (Stage 6) this was wired only onto genuinely virtual occurrences, so `occurrence_date`
/// never already had a materialized `item_id` behind it in practice; as of Stage B of
/// `docs/unify-virtual-materialized-occurrences-plan.md`, the web UI's Skip button calls
/// `skip_or_delete_series_occurrence` below instead, which deletes a materialized
/// occurrence's item first — so by the time this function itself runs, `occurrence_date`
/// is still guaranteed not to have a materialized `item_id` behind it, just via composition
/// rather than by construction. `mark_exdate` clears `item_id` unconditionally regardless,
/// so even a direct call against an already-materialized date would just orphan that item
/// rather than corrupt the occurrence row.
///
/// Stage 10a: rejects (via `require_current_occurrence`) skipping anything but a
/// Task-typed series' current occurrence, before either write below runs — see that
/// function's doc comment for why this replaces Stage 9's forward-jumping behavior.
pub async fn skip_occurrence(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    series_id: &str,
    occurrence_date: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Result<(), ItemError> {
    let series = series_repo.get_series(series_id).await?;
    require_current_occurrence(series_repo, &series, occurrence_date, tz_offset_minutes).await?;
    series_repo.mark_exdate(series_id, occurrence_date).await?;
    // Stage 9: skipping settles the occurrence exactly like completing one does — see
    // record_task_completion's doc comment below for why this is symmetric. Meaningless
    // for an Event-typed series (no completion/cursor concept), so left untouched there.
    // Stage 10 gap 1: cursor_value_for_settlement uses Utc::now() here too, for a
    // completion-basis series — the same symmetry.
    if series.item_type == ItemKind::Task {
        let cursor_value = cursor_value_for_settlement(&series, occurrence_date);
        series_repo.advance_cursor(series_id, cursor_value).await?;
    }
    Ok(())
}

/// Stage B of `docs/unify-virtual-materialized-occurrences-plan.md` — the unified Skip
/// action, wired onto the one Skip button/route regardless of whether `occurrence_date`
/// is still virtual or already materialized. For a materialized occurrence, deletes its
/// item first via the existing `project_items::delete_project_item` (whose own
/// `unlink_deleted_item_occurrence` hook un-materializes the occurrence — deletes its
/// `item_occurrences` row rather than marking it excluded), then runs `skip_occurrence`
/// unchanged. This is a composition of two already-correct primitives, not new mutation
/// logic: a materialized occurrence ends up in exactly the state a virtual one would after
/// the same call — un-materialized, then marked exdate.
pub async fn skip_or_delete_series_occurrence(
    repo: &Arc<dyn ItemRepo>,
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    reminders: &Arc<dyn ReminderRepo>,
    item_dependencies: &Arc<dyn ItemDependencyRepo>,
    requester_user_id: &str,
    series_id: &str,
    occurrence_date: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Result<(), ItemError> {
    let series = series_repo.get_series(series_id).await?;
    if let Some(occurrence) = series_repo
        .get_occurrence(series_id, occurrence_date)
        .await?
        && let Some(item_id) = occurrence.item_id
    {
        project_items::delete_project_item(
            repo,
            projects,
            teams,
            series_repo,
            reminders,
            item_dependencies,
            requester_user_id,
            &series.project_id,
            &item_id,
        )
        .await?;
    }
    skip_occurrence(series_repo, series_id, occurrence_date, tz_offset_minutes).await
}

/// The "Skip to next" row action — bulk-catches-up a Task-typed series whose current occurrence
/// has fallen behind schedule (see `current_occurrence_date`'s own doc comment: a backlogged
/// series' current occurrence can sit arbitrarily far in the past until explicitly settled, one
/// step at a time). Rather than looping the single-step `skip_or_delete_series_occurrence`
/// primitive once per missed cycle, this does the minimum real work: `require_current_occurrence`'s
/// own invariant (only the series' current occurrence is ever reachable/settleable) guarantees no
/// date strictly between the old cursor and the catch-up target can possibly be materialized — the
/// moment any such date was current, it would have had to be explicitly settled to advance the
/// cursor past it, which is exactly the action being taken now. So only the one genuinely real
/// occurrence (today's `current_occurrence_date`, the "most recent past occurrence") needs
/// handling as an actual Skip (deleting a materialized item if present, marking that one date
/// exdate); every older backlog date was never materialized and was never shown anywhere (the
/// Tasks-list/Calendar past-date clamp already drops an unsettled virtual past date
/// unconditionally), so fast-forwarding the cursor past them with no exdate rows of their own is
/// not a loss of any visible state.
///
/// Rejects outright for an Event-typed series (no cursor/current concept at all) and no-ops when
/// the series is already caught up (`current_occurrence_date >= Utc::now()`), mirroring the
/// virtual row's own hidden-when-not-overdue gating.
pub async fn skip_to_next_occurrence(
    repo: &Arc<dyn ItemRepo>,
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    reminders: &Arc<dyn ReminderRepo>,
    item_dependencies: &Arc<dyn ItemDependencyRepo>,
    requester_user_id: &str,
    series_id: &str,
    tz_offset_minutes: i32,
) -> Result<(), ItemError> {
    let series = series_repo.get_series(series_id).await?;
    if series.item_type != ItemKind::Task {
        return Err(ItemError::Invalid(
            "only a Task-typed series has a current occurrence to skip to next".to_string(),
        ));
    }
    let rule = recurrence::parse(&series.recurrence).map_err(ItemError::Invalid)?;
    let current = current_occurrence_date(&series, &rule, tz_offset_minutes);
    if current >= Utc::now() {
        return Ok(());
    }
    // Handles the one real occurrence: deletes a materialized item if present, marks `current`
    // exdate, and (via `skip_occurrence`'s existing `cursor_value_for_settlement`) advances the
    // cursor one step — to `Utc::now()` for a completion-basis series (already enough, see
    // below) or to `current` itself for a fixed-schedule one.
    skip_or_delete_series_occurrence(
        repo,
        projects,
        teams,
        series_repo,
        reminders,
        item_dependencies,
        requester_user_id,
        series_id,
        current,
        tz_offset_minutes,
    )
    .await?;
    // Completion-basis: cursor is now `Utc::now()`, so the next current (`advance_once(now)`) is
    // already in the future — nothing further to do. Fixed-schedule: still possibly behind — fast-
    // forward with pure date math (no further writes, no further exdate rows, see above) to the
    // last occurrence date still before now, then one direct `advance_cursor` call lands the
    // series on the correct current occurrence regardless of how many cycles were skipped.
    if !is_completion_basis(&series) {
        let mut probe = recurrence::advance_once(&rule, current, tz_offset_minutes);
        let mut last_before_now = current;
        while probe < Utc::now() {
            last_before_now = probe;
            probe = recurrence::advance_once(&rule, probe, tz_offset_minutes);
        }
        if last_before_now != current {
            series_repo
                .advance_cursor(series_id, last_before_now)
                .await?;
        }
    }
    Ok(())
}

/// The counterpart to Skip — reverses an exdate-marked occurrence back to virtual. Mirrors
/// `record_task_uncompletion`'s cursor-safety rigor for a Task-typed series: only the
/// occurrence at `cursor_date` (the series' most recently settled one) can be unskipped, the
/// same "one at a time, in order" rule `require_cursor_occurrence` enforces for uncompleting
/// — deliberately does not self-heal past an out-of-order request the way
/// `require_current_occurrence` does for settling, since un-settling has no forward direction
/// to self-heal toward. An Event-typed series has no cursor/current concept, so any
/// exdate-marked occurrence may be unskipped unconditionally. Rejects outright if
/// `occurrence_date` isn't actually marked exdate — nothing to unskip.
pub async fn unskip_occurrence(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    series_id: &str,
    occurrence_date: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Result<(), ItemError> {
    let series = series_repo.get_series(series_id).await?;
    let occurrence = series_repo
        .get_occurrence(series_id, occurrence_date)
        .await?;
    if !occurrence.map(|o| o.is_exdate).unwrap_or(false) {
        return Err(ItemError::Invalid(
            "this occurrence is not skipped".to_string(),
        ));
    }
    if series.item_type == ItemKind::Task {
        if series.cursor_date != Some(occurrence_date) {
            return Err(ItemError::Invalid(format!(
                "cannot unskip this occurrence out of order — only the series' most \
                 recently settled occurrence ({:?}) can be unskipped",
                series.cursor_date
            )));
        }
        // Same shape as record_task_uncompletion's cursor restore: retreat one step, or
        // clear back to the pre-anything-settled None state if this was the anchor.
        if occurrence_date == series.anchor_date {
            series_repo.clear_cursor(series_id, occurrence_date).await?;
        } else {
            let rule = recurrence::parse(&series.recurrence).map_err(ItemError::Invalid)?;
            let previous = recurrence::retreat_once(&rule, occurrence_date, tz_offset_minutes);
            series_repo.retreat_cursor(series_id, previous).await?;
        }
    }
    series_repo
        .delete_occurrence(series_id, occurrence_date)
        .await?;
    Ok(())
}

/// Stage 10a: rejects settling (completing or skipping) anything but a Task-typed
/// series' current occurrence — see `docs/recurring-events-virtual-occurrences-rough-plan.md`'s
/// Stage 10 planning notes, cross-cutting decision. Reverses Stage 9's shipped
/// behavior (commit `652724c`), which let the cursor forward-jump to whatever
/// occurrence was completed/skipped, in any order; occurrences now settle strictly
/// one at a time, in order, via `current_occurrence_date`'s cursor-derived value.
/// "Current" can validly be in the future, present, or past — only settling
/// something *beyond* current is disallowed. Always `Ok` for an Event-typed series
/// (no cursor/current concept, unchanged from today).
///
/// **2026-08-16: self-heals a "current" that's already marked exdate.** A cursor
/// landing exactly on an excluded date should never happen under normal settlement
/// (`skip_occurrence`/`record_task_completion` both always advance one full step past
/// whatever they settle), but it can happen out of band — e.g. deleting a materialized
/// *non-current* future occurrence marks it exdate without touching the cursor (by
/// design — that deletion never happened to be "current" at the time), and the cursor
/// can later walk forward into that same date through entirely normal, one-step-at-a-
/// time settlement. Rather than leaving the series permanently wedged there (the shape
/// of bug that blocked a real production series for six days — see
/// `unlink_deleted_item_occurrence`'s doc comment above), walk forward past any
/// consecutive already-exdate dates before comparing, persisting each step via
/// `advance_cursor` exactly like an automatic skip, so the correction sticks instead of
/// being silently recomputed (and rejected on) every call.
async fn require_current_occurrence(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    series: &ItemSeries,
    occurrence_date: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Result<(), ItemError> {
    if series.item_type != ItemKind::Task {
        return Ok(());
    }
    let rule = recurrence::parse(&series.recurrence).map_err(ItemError::Invalid)?;
    let mut current = current_occurrence_date(series, &rule, tz_offset_minutes);
    while let Some(occurrence) = series_repo.get_occurrence(&series.id, current).await? {
        if !occurrence.is_exdate {
            break;
        }
        series_repo.advance_cursor(&series.id, current).await?;
        current = recurrence::advance_once(&rule, current, tz_offset_minutes);
    }
    if occurrence_date != current {
        return Err(ItemError::Invalid(format!(
            "cannot settle this occurrence out of order — the series' current \
             occurrence is {current}; occurrences must be completed or skipped \
             one at a time, in order"
        )));
    }
    Ok(())
}

/// The Uncomplete-side counterpart to `require_current_occurrence`: `cursor_date`
/// holds the most recently *settled* occurrence's own date directly (not one step
/// past it — see `current_occurrence_date`), so uncompleting is only ever valid
/// against `occurrence_date == series.cursor_date` exactly. Deliberately does not
/// self-heal past an exdate the way `require_current_occurrence` does: if the
/// cursor's own occurrence is exdate, the most recent settlement was a Skip, not a
/// completion, so there's nothing here to uncomplete — the user needs to unskip that
/// occurrence first (issues.md's still-open "unskip" item), not have this silently
/// walk further back to some earlier completion instead.
async fn require_cursor_occurrence(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    series: &ItemSeries,
    occurrence_date: DateTime<Utc>,
) -> Result<(), ItemError> {
    if series.item_type != ItemKind::Task {
        return Ok(());
    }
    let Some(cursor) = series.cursor_date else {
        return Err(ItemError::Invalid(
            "cannot uncomplete this occurrence — the series has no settled occurrence yet"
                .to_string(),
        ));
    };
    if let Some(occurrence) = series_repo.get_occurrence(&series.id, cursor).await?
        && occurrence.is_exdate
    {
        return Err(ItemError::Invalid(format!(
            "cannot uncomplete this occurrence — the series' most recently settled \
             occurrence ({cursor}) was skipped, not completed; unskip it before \
             uncompleting an earlier occurrence"
        )));
    }
    if occurrence_date != cursor {
        return Err(ItemError::Invalid(format!(
            "cannot uncomplete this occurrence out of order — the series' most recently \
             completed occurrence is {cursor}; occurrences must be uncompleted one at a \
             time, in order"
        )));
    }
    Ok(())
}

/// Stage 10a: the Complete-side counterpart to `require_current_occurrence`, called
/// from `project_items::update_project_item` *before* it persists a `complete: true`
/// request — unlike `record_task_completion` below (a post-persistence cursor-advance
/// hook), this one can actually reject the request outright, so it has to run first.
/// Cheap no-op for the overwhelmingly common case (item never came from a series),
/// same shape as `record_task_completion`/`unlink_deleted_item_occurrence`.
pub async fn validate_completable(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    item_id: &str,
    tz_offset_minutes: i32,
) -> Result<(), ItemError> {
    if let Some(occurrence) = series_repo.find_occurrence_by_item_id(item_id).await? {
        let series = series_repo.get_series(&occurrence.series_id).await?;
        require_current_occurrence(
            series_repo,
            &series,
            occurrence.occurrence_date,
            tz_offset_minutes,
        )
        .await?;
        require_child_occurrences_materialized(series_repo, &series.id, occurrence.occurrence_date)
            .await?;
    }
    Ok(())
}

/// Decision 4 of the sub-items plan: an occurrence cannot complete while any of its series'
/// sub-item definitions is still virtual for that cycle. Every sub-item is mandatory — there is
/// deliberately no Skip, because a general skip would reduce "mandatory" to "mandatory unless
/// you click skip" and pre-empt the per-sub-item non-blocking flag that is the principled way to
/// waive one (not in scope here).
///
/// This only has to cover the **never-materialized** case. A materialized-but-incomplete
/// sub-item is an ordinary structural child of the occurrence's item, so
/// `has_incomplete_children` in `service::items`/`team_items` already blocks on it — which is
/// why this needs no `ItemRepo` of its own.
///
/// The error names the outstanding sub-items rather than returning a bare "cannot complete":
/// the Tasks-list row checkbox posts straight into
/// `complete_project_item_series_occurrence_form`, which materializes and completes in one go,
/// so this rejection is what a user sees after a single click with no other context.
async fn require_child_occurrences_materialized(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    series_id: &str,
    occurrence_date: DateTime<Utc>,
) -> Result<(), ItemError> {
    let children = series_repo.list_series_children(series_id).await?;
    if children.is_empty() {
        return Ok(());
    }
    // A single-date range rather than one `get_child_occurrence` per definition — `BETWEEN` is
    // inclusive at both ends, so this is exactly the cycle's own rows.
    let materialized = series_repo
        .list_child_occurrences_for_series(series_id, occurrence_date, occurrence_date)
        .await?;
    let done: HashSet<&str> = materialized.iter().map(|o| o.child_id.as_str()).collect();
    let pending: Vec<&str> = children
        .iter()
        .filter(|c| !done.contains(c.id.as_str()))
        .map(|c| c.name.as_str())
        .collect();
    if !pending.is_empty() {
        return Err(ItemError::Invalid(format!(
            "complete this occurrence's sub-items first: {}",
            pending.join(", ")
        )));
    }
    Ok(())
}

/// The Uncomplete-side counterpart to `validate_completable`, called from
/// `project_items::update_project_item` before it persists a `complete: false`
/// request on an item that's currently complete — see `require_cursor_occurrence`'s
/// doc comment for the rule it enforces. `record_task_uncompletion` below is this
/// function's post-persistence counterpart, mirroring `record_task_completion`.
pub async fn validate_uncompletable(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    item_id: &str,
) -> Result<(), ItemError> {
    if let Some(occurrence) = series_repo.find_occurrence_by_item_id(item_id).await? {
        let series = series_repo.get_series(&occurrence.series_id).await?;
        require_cursor_occurrence(series_repo, &series, occurrence.occurrence_date).await?;
    }
    Ok(())
}

/// Stage 6's original resolution of stage 3's deferred "what happens to a materialized
/// occurrence's item when it's skipped" question was to make item-delete double as Skip
/// for a materialized occurrence (mark it exdate). **2026-08-16, second pass:** reversed
/// that — deleting an item is not the same intent as explicitly skipping a series
/// occurrence (see `mark_exdate`'s doc comment: Skip is now the *only* path that sets
/// `is_exdate`), so this un-materializes the occurrence instead, by deleting its
/// `item_occurrences` row outright rather than marking it excluded. The date goes back to
/// being a plain virtual occurrence — re-materializable, and if it happened to be the
/// series' current occurrence, it's simply current-and-itemless again rather than
/// current-and-permanently-stuck.
///
/// That reversal is also what fixes the real bug that motivated this: a series whose
/// *current* occurrence's item gets deleted used to leave `cursor_date` untouched behind
/// a now-exdate'd date, and since Stage 10a made settling strictly one-at-a-time/in-order,
/// the series got permanently stuck believing that dead date was still current — every
/// later occurrence, even ones already materialized and worked on, became uncompletable
/// with "cannot settle this occurrence out of order". (An earlier same-day fix patched
/// this by conditionally advancing the cursor at delete time — since removed, because
/// un-materializing needs no such special case: `current_occurrence_date` is derived
/// purely from `cursor_date`/`anchor_date`, never from `item_occurrences` rows, so leaving
/// the cursor untouched and just deleting the row already produces the right outcome —
/// the same date stays current, just re-materializable instead of dead.) Real-world case:
/// a family's daily dog-walk/poop-pickup series each had their very first materialized
/// occurrence's item deleted early on; both series sat frozen on that stale date for six
/// days until someone tried to complete today's and got rejected.
///
/// Called from `project_items::delete_project_item` itself, after every item delete, not
/// from a series-specific route — a materialized occurrence's item has no visible marker
/// distinguishing it from an ordinary Event, and there's still no dedicated
/// materialized-occurrence "un-skip"/delete UI, so plain item-delete is the mechanism. A
/// `None` result (the overwhelmingly common case — most deleted items never came from a
/// series) is a normal, cheap no-op.
pub async fn unlink_deleted_item_occurrence(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    item_id: &str,
) -> Result<(), ItemError> {
    if let Some(occurrence) = series_repo.find_occurrence_by_item_id(item_id).await? {
        series_repo
            .delete_occurrence(&occurrence.series_id, occurrence.occurrence_date)
            .await?;
    }
    Ok(())
}

/// The sub-item counterpart of `unlink_deleted_item_occurrence`, wired into exactly the same
/// places: `project_items::delete_project_item` for the top-level id, and the recursive
/// child-delete loops in `items::delete_item`/`team_items::delete_team_item` for every
/// descendant. That recursive placement is the load-bearing half — a materialized sub-item is
/// by construction a *child* of its occurrence's item, so deleting or skipping the parent
/// occurrence reaches it only through those loops, never through the top-level call. Missing it
/// is the same bug `delete_project_item_unlinks_a_series_materialized_descendant` regression-
/// tests for at the parent level: a `series_child_occurrences` row left pointing at a deleted
/// `item_id` forever.
///
/// Deleting the item un-materializes the cycle rather than excluding it — the definition still
/// exists, so the sub-item reappears as virtual on the next render and still blocks its parent's
/// completion. That mirrors `unlink_deleted_item_occurrence`'s own delete-is-not-skip stance.
/// The way to be rid of a sub-item is to delete its definition.
pub async fn unlink_deleted_child_occurrence(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    item_id: &str,
) -> Result<(), ItemError> {
    if let Some(occurrence) = series_repo
        .find_child_occurrence_by_item_id(item_id)
        .await?
    {
        series_repo
            .delete_child_occurrence(&occurrence.child_id, occurrence.occurrence_date)
            .await?;
    }
    Ok(())
}

/// Stage 10 gap 1: whether `series` measures its next occurrence from *actual
/// settlement time* rather than the fixed schedule — see `ItemSeries::basis`'s doc
/// comment. A plain literal-string check, following the `Item::recurrence_basis`
/// precedent CLAUDE.md documents (`ItemType` is the deliberate exception to that
/// norm, not this).
pub fn is_completion_basis(series: &ItemSeries) -> bool {
    series.basis.as_deref() == Some("COMPLETION")
}

/// Stage 2 of docs/assignment-rotation-plan.md: index of `occurrence_date` within
/// `rule`'s sequence starting at `anchor`, 0-based. `occurrence_date` is always itself
/// a member of that sequence (every caller derives it from the same rule/anchor), so
/// the `occurrences_between` count this reads is never empty in practice. O(occurrences
/// so far) rather than O(1) — accepted tradeoff, see the design doc's "Known accepted
/// tradeoff" note.
fn occurrence_index(
    rule: &recurrence::RecurrenceRule,
    anchor: DateTime<Utc>,
    occurrence_date: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> usize {
    recurrence::occurrences_between(rule, anchor, anchor, occurrence_date, tz_offset_minutes).len()
        - 1
}

/// Pure: same inputs always produce the same assignee, regardless of materialization
/// order, skip history, or which occurrence is touched first — no stored "whose turn"
/// cursor, per docs/assignment-rotation-plan.md's stateless-rotation decision.
///
/// `pub(crate)` as of Stage 3 of the templates-assignment work — also called directly
/// by `service::items::resolve_template_assignment`, which derives its own `index` from
/// a firing *count* (`ItemRepo::list_by_source_template`) rather than this module's
/// calendar-based `occurrence_index`, since a template has no recurrence rule to run
/// that math against. This function itself is just `rotation[index % rotation.len()]`,
/// with no series-specific knowledge, so both callers share it unchanged.
pub(crate) fn rotation_assignee(rotation: &[String], index: usize) -> Option<&String> {
    if rotation.is_empty() {
        None
    } else {
        Some(&rotation[index % rotation.len()])
    }
}

/// Stage 2: resolves a materializing occurrence's assignee — the series' fixed
/// `assigned_to_user_id` if set, otherwise (when the series is rotating) whichever
/// rotation member is up for `occurrence_date`, computed fresh via `occurrence_index`/
/// `rotation_assignee`. The rotation-membership query only runs on the "series has no
/// fixed assignee" path, since a fixed-assignee series never has rotation members to
/// begin with (`resolve_series_assignment` enforces the two are mutually exclusive).
///
/// `pub(crate)` as of Stage 4 (`docs/assignment-rotation-plan.md`) — also called
/// directly by `project_tasks::handlers` to resolve a still-virtual occurrence's
/// preview/edit-form assignee before it's materialized, not just at materialization
/// time itself.
pub(crate) async fn resolve_occurrence_assignee(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    series: &ItemSeries,
    occurrence_date: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Result<Option<String>, ItemError> {
    if series.assigned_to_user_id.is_some() {
        return Ok(series.assigned_to_user_id.clone());
    }
    let rotation = series_repo.list_rotation_members(&series.id).await?;
    if rotation.is_empty() {
        return Ok(None);
    }
    let rule = recurrence::parse(&series.recurrence).map_err(ItemError::Invalid)?;
    let index = occurrence_index(
        &rule,
        series.anchor_date,
        occurrence_date,
        tz_offset_minutes,
    );
    Ok(rotation_assignee(&rotation, index).cloned())
}

/// Stage 4 of docs/assignment-rotation-plan.md — resolves the series row/list view's
/// "who's up now" display (open question 4, resolved 2026-08-20): the series' fixed
/// assignee if any, otherwise (for a rotating Task series) the *current* occurrence's
/// resolved rotation assignee — the same "next thing to work on" occurrence
/// `current_occurrence_date` already surfaces elsewhere, not the whole rotation set and
/// not the next occurrence. An Event-typed series can never rotate (`resolve_series_
/// assignment`'s Task-only gate), so this falls straight through to the plain
/// `assigned_to_user_id` for anything but a Task series, identical to today's display.
pub async fn current_series_assignee(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    series: &ItemSeries,
    tz_offset_minutes: i32,
) -> Result<Option<String>, ItemError> {
    if series.item_type != ItemKind::Task || series.assigned_to_user_id.is_some() {
        return Ok(series.assigned_to_user_id.clone());
    }
    let rule = recurrence::parse(&series.recurrence).map_err(ItemError::Invalid)?;
    let occurrence_date = current_occurrence_date(series, &rule, tz_offset_minutes);
    resolve_occurrence_assignee(series_repo, series, occurrence_date, tz_offset_minutes).await
}

/// Stage 10 gap 1: the date to advance a Task-typed series' cursor to when settling
/// (completing or skipping) `occurrence_date` — `Utc::now()` for a completion-basis
/// series (measuring the next occurrence from when it was actually settled, not its
/// nominal date), otherwise `occurrence_date` itself (today's only behavior,
/// unchanged). Shared by `record_task_completion` and `skip_occurrence` so Complete
/// and Skip stay symmetric, matching Stage 9's existing "settling is settling" design.
fn cursor_value_for_settlement(
    series: &ItemSeries,
    occurrence_date: DateTime<Utc>,
) -> DateTime<Utc> {
    if is_completion_basis(series) {
        Utc::now()
    } else {
        occurrence_date
    }
}

/// Stage 9: called after `service::project_items::update_project_item` successfully
/// transitions an item to `complete: true`. A cheap no-op for the overwhelmingly common
/// case (the item never came from a series, or came from an Event-typed one, which has
/// no completion/cursor concept) — same shape as `unlink_deleted_item_occurrence`.
///
/// Stage 10a: by the time this runs, `validate_completable` has already rejected any
/// attempt to complete anything but the series' current occurrence, so this always
/// advances the cursor by exactly one step — `advance_cursor`'s own forward-only max
/// is now a pure idempotency guard against a redundant call, not something resolving a
/// genuine out-of-order jump (that possibility no longer exists).
///
/// Stage 10 gap 1: for a completion-basis series, advances the cursor to `Utc::now()`
/// (via `cursor_value_for_settlement`) instead of the occurrence's nominal date.
pub async fn record_task_completion(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    item_id: &str,
) -> Result<(), ItemError> {
    if let Some(occurrence) = series_repo.find_occurrence_by_item_id(item_id).await? {
        let series = series_repo.get_series(&occurrence.series_id).await?;
        if series.item_type == ItemKind::Task {
            let cursor_value = cursor_value_for_settlement(&series, occurrence.occurrence_date);
            series_repo
                .advance_cursor(&occurrence.series_id, cursor_value)
                .await?;
        }
    }
    Ok(())
}

/// Post-persistence counterpart to `record_task_completion`, called after a successful
/// `complete: false` update. `validate_uncompletable` has already rejected anything but
/// the series' most recently settled occurrence by the time this runs, so restoring the
/// cursor is always exactly one step back: `retreat_once`, computed from the occurrence's
/// own nominal date (not `cursor_value_for_settlement`/`Utc::now()` — a completion-basis
/// series' cursor value at settlement time is unrecoverable, but it doesn't matter here,
/// since any cursor value X with `advance_once(X) == occurrence_date` makes the just-
/// uncompleted occurrence current again, and `retreat_once` gives exactly that X by
/// construction). The one exception is uncompleting the series' very first (anchor)
/// occurrence — there's no earlier occurrence for `retreat_once` to land on, so the
/// cursor goes back to its pre-anything-settled `None` state instead.
pub async fn record_task_uncompletion(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    item_id: &str,
    tz_offset_minutes: i32,
) -> Result<(), ItemError> {
    if let Some(occurrence) = series_repo.find_occurrence_by_item_id(item_id).await? {
        let series = series_repo.get_series(&occurrence.series_id).await?;
        if series.item_type == ItemKind::Task {
            if occurrence.occurrence_date == series.anchor_date {
                series_repo
                    .clear_cursor(&series.id, occurrence.occurrence_date)
                    .await?;
            } else {
                let rule = recurrence::parse(&series.recurrence).map_err(ItemError::Invalid)?;
                let previous =
                    recurrence::retreat_once(&rule, occurrence.occurrence_date, tz_offset_minutes);
                series_repo.retreat_cursor(&series.id, previous).await?;
            }
        }
    }
    Ok(())
}

/// Stage 9: the single "next occurrence to work on" date for a Task-typed series —
/// tracked via `cursor_date` rather than derived by scanning every past occurrence back
/// to the anchor, which doesn't scale for an old, faithfully-completed series. Unlike
/// `recurrence::next_date` (which the legacy single-row mechanism still uses), this can
/// legitimately land in the past: a backlogged series' current occurrence stays exactly
/// there until it's explicitly completed or skipped, one step at a time. A fresh series
/// (`cursor_date: None`) starts at its own `anchor_date` — the very first occurrence,
/// not one step past it.
///
/// `rule` is taken pre-parsed rather than re-parsing `series.recurrence` here, since
/// every caller already has it (a series with an unparseable `recurrence` has no
/// well-defined current occurrence at all — callers skip such series entirely rather
/// than calling this).
pub fn current_occurrence_date(
    series: &ItemSeries,
    rule: &recurrence::RecurrenceRule,
    tz_offset_minutes: i32,
) -> DateTime<Utc> {
    match series.cursor_date {
        Some(cursor) => recurrence::advance_once(rule, cursor, tz_offset_minutes),
        None => series.anchor_date,
    }
}

/// Where a Task series' settled `cursor` belongs on its (possibly just-edited) schedule
/// `anchor`/`rule`: the latest occurrence of that schedule on or before the end of the
/// cursor's own local day, or `None` (start over at the new anchor) when the new schedule
/// has nothing that early.
///
/// The cursor is otherwise never re-derived from the anchor — `current_occurrence_date` is
/// `advance_once(cursor)` — so leaving it alone after an edit keeps the *old* schedule
/// alive: every completion re-settles at the old time of day and the new anchor's dates
/// never become current (a daily series moved from 7:59 PM to 3:30 PM kept surfacing at
/// 7:59 PM). Snapping by *local day* rather than to the latest occurrence before the
/// cursor instant is what makes "I already did today's" survive the edit in both
/// directions: moving 7:59 PM → 3:30 PM treats that day's 3:30 PM as done (it's before
/// the cursor), and moving 3:30 PM → 9 PM treats that day's 9 PM as done too (it's after
/// the cursor, but the same day), rather than asking for the day a second time.
pub(crate) fn realigned_cursor(
    rule: &recurrence::RecurrenceRule,
    anchor: DateTime<Utc>,
    cursor: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Option<DateTime<Utc>> {
    let end_of_cursor_day = recurrence::apply_end_of_day(cursor, tz_offset_minutes);
    if anchor > end_of_cursor_day {
        return None;
    }
    recurrence::occurrences_between(rule, anchor, anchor, end_of_cursor_day, tz_offset_minutes)
        .last()
        .copied()
}

/// Stage 4a's plain CRUD passthroughs, gated by project *membership* (not admin) —
/// a series is project-scoped content like a template, not a role/points-authority
/// action, so it follows `create_project_template`'s auth level rather than
/// `update_project`'s.
#[derive(Debug, Default)]
pub struct CreateItemSeriesParams {
    pub project_id: String,
    pub name: String,
    pub description: Option<String>,
    pub event_type: Option<String>,
    pub recurrence: String,
    pub anchor_date: DateTime<Utc>,
    pub item_type: ItemKind,
    pub basis: Option<String>,
    pub assigned_to_user_id: Option<String>,
    /// Stage 2 of docs/assignment-rotation-plan.md — mutually exclusive with
    /// `assigned_to_user_id`, validated in `resolve_series_assignment`.
    pub rotation_user_ids: Option<Vec<String>>,
    pub points: Option<i32>,
    pub priority: Option<i32>,
}

/// Stage 7b: a series can only ever materialize Task or Event occurrences —
/// mirrors the recurrence+parentItemId rejection precedent in `service::items`.
fn validate_series_item_type(item_type: ItemKind) -> Result<(), ItemError> {
    if item_type != ItemKind::Task && item_type != ItemKind::Event {
        return Err(ItemError::Invalid(
            "series item_type must be TASK or EVENT".to_string(),
        ));
    }
    Ok(())
}

/// Parse `recurrence` and return its canonical spelling. Runs on every create/update so a
/// bad pattern is rejected at save time rather than surfacing as an error when the series
/// is later read, and equivalent spellings are stored identically.
fn normalize_series_recurrence(recurrence: &str) -> Result<String, ItemError> {
    recurrence::parse(recurrence)
        .map(|r| r.canonical())
        .map_err(ItemError::Invalid)
}

/// Move `anchor` onto its own schedule: the first occurrence of `recurrence` on or after
/// the anchor's local day (`recurrence::first_on_or_after`). Runs on every create/update,
/// alongside `normalize_series_recurrence`, because a fresh Task series' current
/// occurrence *is* its anchor (`current_occurrence_date`) while every list, the rotation
/// index and `realigned_cursor` read `occurrences_between`, which omits an off-pattern
/// anchor. Unsnapped, "every month on the 2nd sunday" anchored on Dec 20 had a current
/// occurrence that never rendered and a Jan 10 row that was rejected as out of order —
/// and `occurrence_index` underflowed on it. A no-op for an anchor already on schedule.
/// Existing rows are not migrated; an off-pattern one is fixed by its next save.
fn snap_series_anchor(
    recurrence: &str,
    anchor: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Result<DateTime<Utc>, ItemError> {
    let rule = recurrence::parse(recurrence).map_err(ItemError::Invalid)?;
    Ok(recurrence::first_on_or_after(
        &rule,
        anchor,
        tz_offset_minutes,
    ))
}

/// What saving `recurrence`/`anchor` would store, for a form's live preview: the canonical
/// recurrence, the snapped anchor (and whether it moved), and the next `count` occurrences
/// on or after `now` (or after the anchor, if that's later). Built from the same
/// `normalize_series_recurrence`/`snap_series_anchor` the save path runs, so the preview
/// can't drift from what `create_series`/`update_series` actually persist.
#[derive(Debug, Clone, PartialEq)]
pub struct SchedulePreview {
    pub recurrence: String,
    pub anchor_date: DateTime<Utc>,
    pub anchor_moved: bool,
    /// The rule fixes its own time of day ("... at 8am"), so occurrence times are
    /// meaningful to display even if the anchor's own time was defaulted.
    pub has_time_override: bool,
    pub upcoming: Vec<DateTime<Utc>>,
}

/// Pure (no repo access, no membership check): it reads nothing but its arguments, so
/// there's nothing in a project to protect. An `Err` is the same parse error saving would
/// return, which is the preview's other job — showing the supported phrasings.
pub fn preview_schedule(
    recurrence: &str,
    anchor: DateTime<Utc>,
    now: DateTime<Utc>,
    count: usize,
    tz_offset_minutes: i32,
) -> Result<SchedulePreview, ItemError> {
    let canonical = normalize_series_recurrence(recurrence)?;
    let anchor_date = snap_series_anchor(&canonical, anchor, tz_offset_minutes)?;
    let rule = recurrence::parse(&canonical).map_err(ItemError::Invalid)?;
    let from = anchor_date.max(now);
    let upcoming = recurrence::occurrences_between(
        &rule,
        anchor_date,
        from,
        from + chrono::Duration::days(731),
        tz_offset_minutes,
    )
    .into_iter()
    .take(count)
    .collect();
    Ok(SchedulePreview {
        recurrence: canonical,
        anchor_date,
        anchor_moved: anchor_date != anchor,
        has_time_override: rule.time_override.is_some(),
        upcoming,
    })
}

/// The only two legal values for `basis` are `None` and `Some("COMPLETION")` — see
/// `ItemSeries::basis`'s doc comment, including why the once-legal `"DUE_DATE"` is now
/// rejected like any other unrecognized string rather than silently treated as `None`.
/// `COMPLETION` is further restricted to a `Task`-typed series (Event-typed series have
/// no completion/cursor concept) with an "every N days/weeks/months/years" `recurrence`
/// pattern — a fixed weekday or day-of-month has no well-defined "N units after actual
/// completion" interpretation. `recurrence` is re-parsed here rather than threaded in
/// pre-parsed, since `create_series`/`update_series` don't otherwise need a parsed
/// `RecurrenceRule` for anything else.
fn validate_series_basis(
    item_type: ItemKind,
    basis: &Option<String>,
    recurrence: &str,
) -> Result<(), ItemError> {
    match basis.as_deref() {
        None => Ok(()),
        Some("COMPLETION") => {
            if item_type != ItemKind::Task {
                return Err(ItemError::Invalid(
                    "basis: COMPLETION is only valid on a TASK series".to_string(),
                ));
            }
            let rule = recurrence::parse(recurrence).map_err(ItemError::Invalid)?;
            if !matches!(
                rule.unit,
                recurrence::RecurrenceUnit::Days
                    | recurrence::RecurrenceUnit::Weeks
                    | recurrence::RecurrenceUnit::Months
                    | recurrence::RecurrenceUnit::Years
            ) {
                return Err(ItemError::Invalid(
                    "basis: COMPLETION is only valid for \"every N days/weeks/months/years\" \
                     patterns, not a fixed weekday or day-of-month"
                        .to_string(),
                ));
            }
            Ok(())
        }
        Some(other) => Err(ItemError::Invalid(format!(
            "basis: {other:?} is not a recognized value — the only supported value is \
             COMPLETION (TASK series only); omit basis for the default"
        ))),
    }
}

/// Stage 7c originally let `event_type` through on an `Event`-typed series (rejecting it
/// only on a `Task` series, whose materialized `Item` has no `event_type` slot to begin
/// with — `ItemType::Task` carries no such field, see `domain::item::ItemType`). As of 2026-08-15, `event_type` is unconditionally unsupported on *any*
/// series, Task or Event: `get_or_materialize_occurrence` routes through the same
/// `create_project_item` call path the legacy per-creation template-trigger mechanism
/// (CLAUDE.md's Events section — matching `event_type` to auto-copy a template's children
/// onto a newly created `Event`) hooks into, so an `Event`-typed series with `event_type`
/// set would refire that legacy trigger on *every* materialization, independently of and
/// potentially conflicting with the series' own child-carry-forward design (Stage 10 gap
/// 3, see `docs/recurring-events-virtual-occurrences-rough-plan.md`). A `Task` series
/// already covers "I want this to recur" without that indirection. Deliberately left as a
/// plain unconditional rejection rather than removed from the model entirely — revisiting
/// it (e.g. once gap 3 lands, or if these two mechanisms are made to cooperate on purpose)
/// only means loosening this one check, not a schema change.
fn validate_series_event_type(event_type: &Option<String>) -> Result<(), ItemError> {
    if event_type.is_some() {
        return Err(ItemError::Invalid(
            "event_type is not currently supported on an item series".to_string(),
        ));
    }
    Ok(())
}

/// Task-only, same shape as `validate_series_item_type`'s own rejection — but unlike
/// `resolve_series_assignment` (points/assignment), never gated on a team-backed
/// project or project-admin authority. Mirrors `Item::validate`'s own 1–4 range check
/// (root CLAUDE.md's Priority section).
fn validate_series_priority(item_type: ItemKind, priority: Option<i32>) -> Result<(), ItemError> {
    if let Some(p) = priority {
        if item_type != ItemKind::Task {
            return Err(ItemError::Invalid(
                "priority is only valid on a TASK series".to_string(),
            ));
        }
        if !(1..=4).contains(&p) {
            return Err(ItemError::Invalid(
                "priority must be between 1 and 4".to_string(),
            ));
        }
    }
    Ok(())
}

/// Points/assignment are only meaningful on a `Task`-typed series on a team-backed
/// project — mirrors `TeamAssignment`'s item-level restriction (CLAUDE.md's Points
/// section: personal-project items never carry a `TeamAssignment` at all; an
/// `Event`-typed item has no such concept either). Neither field ever applies to an
/// `Event` series, matching `validate_series_priority`'s "reject early, at the
/// input boundary" precedent, rather than silently dropping — a caller explicitly
/// requesting assignment/points on the wrong kind of series is almost certainly a
/// mistake worth surfacing, not a value worth quietly discarding.
///
/// `points`, once past that boundary check, follows `create_team_item`'s existing
/// authority convention instead: settable only by that project's admin, with a
/// non-admin's requested value silently dropped rather than rejecting the whole
/// request (name/recurrence/etc. are still perfectly valid on their own).
/// `assigned_to_user_id` has no such authority gate — any project member may set who
/// a series' occurrences go to — but is validated via `resolve_project_assignee` the
/// same way an item's own `assignedToUserId` is, so it must actually be a member of
/// the series' project.
///
/// Stage 2 of docs/assignment-rotation-plan.md: `rotation_user_ids` is the rotating
/// alternative to `assigned_to_user_id` — the two are mutually exclusive (setting one
/// clears the other), validated here rather than schema-side (Smithy has no clean
/// "exactly one of" constraint). Each rotation member is validated via
/// `resolve_project_assignee` exactly like the fixed case, one at a time (there's no
/// bulk variant — a rotation is realistically a handful of people, not worth a new
/// query shape). An explicitly-provided but empty list is rejected rather than treated
/// as "no rotation" — ambiguous with "clear it", same precedent as the item_type/
/// event_type either-or checks elsewhere in this file.
async fn resolve_series_assignment(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    project_id: &str,
    requester_user_id: &str,
    item_type: ItemKind,
    assigned_to_user_id: Option<String>,
    rotation_user_ids: Option<Vec<String>>,
    points: Option<i32>,
) -> Result<(Option<String>, Vec<String>, Option<i32>), ItemError> {
    if assigned_to_user_id.is_some() && rotation_user_ids.is_some() {
        return Err(ItemError::Invalid(
            "assignedToUserId and rotationUserIds are mutually exclusive".to_string(),
        ));
    }
    if let Some(ids) = &rotation_user_ids
        && ids.is_empty()
    {
        return Err(ItemError::Invalid(
            "rotationUserIds cannot be explicitly empty — omit it to clear the rotation"
                .to_string(),
        ));
    }
    if assigned_to_user_id.is_none() && rotation_user_ids.is_none() && points.is_none() {
        return Ok((None, Vec::new(), None));
    }
    if item_type != ItemKind::Task {
        return Err(ItemError::Invalid(
            "assignedToUserId/rotationUserIds/points are only valid on a TASK series".to_string(),
        ));
    }
    let project = projects.get(project_id).await?;
    if project.team_id.is_none() {
        return Err(ItemError::Invalid(
            "assignedToUserId/rotationUserIds/points require a team-backed project".to_string(),
        ));
    }
    let resolved_assignee =
        resolve_project_assignee(projects, project_id, assigned_to_user_id).await?;
    let mut resolved_rotation = Vec::new();
    for user_id in rotation_user_ids.into_iter().flatten() {
        // `resolve_project_assignee` only returns `None` when given `None` — we always
        // pass `Some`, so the result is always `Some` too.
        if let Some(resolved) =
            resolve_project_assignee(projects, project_id, Some(user_id)).await?
        {
            resolved_rotation.push(resolved);
        }
    }
    let resolved_points = if points.is_some()
        && require_project_admin(projects, teams, project_id, requester_user_id)
            .await
            .is_ok()
    {
        points
    } else {
        None
    };
    Ok((resolved_assignee, resolved_rotation, resolved_points))
}

pub async fn create_series(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    params: CreateItemSeriesParams,
    tz_offset_minutes: i32,
) -> Result<String, ItemError> {
    require_project_member(projects, teams, &params.project_id, requester_user_id).await?;
    validate_series_item_type(params.item_type)?;
    validate_series_event_type(&params.event_type)?;
    let recurrence = normalize_series_recurrence(&params.recurrence)?;
    let params = CreateItemSeriesParams {
        anchor_date: snap_series_anchor(&recurrence, params.anchor_date, tz_offset_minutes)?,
        recurrence,
        ..params
    };
    validate_series_basis(params.item_type, &params.basis, &params.recurrence)?;
    validate_series_priority(params.item_type, params.priority)?;
    let (assigned_to_user_id, rotation_user_ids, points) = resolve_series_assignment(
        projects,
        teams,
        &params.project_id,
        requester_user_id,
        params.item_type,
        params.assigned_to_user_id,
        params.rotation_user_ids,
        params.points,
    )
    .await?;
    let series_id = series_repo
        .create_series(&ItemSeries {
            id: String::new(),
            project_id: params.project_id,
            name: params.name,
            description: params.description,
            event_type: params.event_type,
            recurrence: params.recurrence,
            anchor_date: params.anchor_date,
            item_type: params.item_type,
            // A new series has never settled an occurrence yet — its "current" one is
            // its own anchor_date (see current_occurrence_date below).
            cursor_date: None,
            basis: params.basis,
            assigned_to_user_id,
            points,
            priority: params.priority,
        })
        .await?;
    if !rotation_user_ids.is_empty() {
        series_repo
            .set_rotation_members(&series_id, &rotation_user_ids)
            .await?;
    }
    Ok(series_id)
}

pub async fn get_series(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    item_series: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    series_id: &str,
) -> Result<ItemSeries, ItemError> {
    let series = item_series.get_series(series_id).await?;
    require_project_member(projects, teams, &series.project_id, requester_user_id).await?;
    Ok(series)
}

pub async fn duplicate_series(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    item_series: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    series_id: &str,
) -> Result<(), ItemError> {
    let mut series = item_series.get_series(series_id).await?;
    require_project_member(projects, teams, &series.project_id, requester_user_id).await?;
    series.name = format!("{} (copy)", series.name);
    let new_series_id = item_series.create_series(&series).await?;
    let rotation = item_series.list_rotation_members(series_id).await?;
    if !rotation.is_empty() {
        item_series
            .set_rotation_members(&new_series_id, &rotation)
            .await?;
    }
    // Definitions copy; their per-cycle materialization state deliberately does not — the copy
    // is a fresh series with nothing settled, exactly as `item_occurrences` rows aren't copied
    // above either.
    for child in item_series.list_series_children(series_id).await? {
        let copy = ItemSeriesChild {
            series_id: new_series_id.clone(),
            ..child
        };
        item_series.create_series_child(&copy).await?;
    }
    Ok(())
}

/// Orphan, not cascade — deletes the series, its `item_occurrences` rows, and its sub-item
/// definitions plus their `series_child_occurrences` rows, but never touches `items`. Every
/// already-materialized occurrence (and every already-materialized sub-item nested under one)
/// survives as a plain standalone item, matching `unlink_source_event_tasks`'s precedent for an
/// independent dependent.
/// See item_series.smithy's `DeleteItemSeries` doc comment. Gated by project membership,
/// same authority level as create/update/list above (a series is project-scoped content
/// like a template, not a role/points-authority action).
pub async fn delete_series(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    series_id: &str,
) -> Result<(), ItemError> {
    let series = series_repo.get_series(series_id).await?;
    require_project_member(projects, teams, &series.project_id, requester_user_id).await?;
    series_repo
        .delete_series_children_for_series(series_id)
        .await?;
    series_repo.delete_series(series_id).await?;
    Ok(())
}

#[derive(Debug, Default)]
pub struct UpdateItemSeriesParams {
    pub name: String,
    pub description: Option<String>,
    pub event_type: Option<String>,
    pub recurrence: String,
    pub anchor_date: DateTime<Utc>,
    pub item_type: ItemKind,
    pub basis: Option<String>,
    pub assigned_to_user_id: Option<String>,
    /// Stage 2 of docs/assignment-rotation-plan.md — mutually exclusive with
    /// `assigned_to_user_id`, validated in `resolve_series_assignment`.
    pub rotation_user_ids: Option<Vec<String>>,
    pub points: Option<i32>,
    pub priority: Option<i32>,
}

pub async fn update_series(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    series_id: &str,
    params: UpdateItemSeriesParams,
    tz_offset_minutes: i32,
) -> Result<(), ItemError> {
    let current = series_repo.get_series(series_id).await?;
    require_project_member(projects, teams, &current.project_id, requester_user_id).await?;
    validate_series_item_type(params.item_type)?;
    // A series' kind is fixed at creation (2026-09-05). It used to be a plain full-replace
    // field like `recurrence`, so editing a series could flip Task↔Event — which left every
    // already-materialized occurrence at the old kind while future ones materialized at the
    // new one, and silently orphaned whatever kind-specific state the old kind carried
    // (sub-item definitions, cursor, points/assignment). Rejected rather than silently
    // carried forward from `current`, so a caller that thinks it's changing the kind finds
    // out. `item_type` stays on the wire and in `UpdateItemSeriesParams` for now — see
    // docs/issues_and_features.md for the follow-up that removes it from the Smithy input,
    // the CLI and MCP, and for the `TaskSeries`/`EventSeries` domain split that would make
    // this unrepresentable rather than merely rejected.
    if params.item_type != current.item_type {
        return Err(ItemError::Invalid(
            "a series' item type is fixed when it is created and cannot be changed".to_string(),
        ));
    }
    validate_series_event_type(&params.event_type)?;
    let recurrence = normalize_series_recurrence(&params.recurrence)?;
    // Snapped before `realigned_cursor` below, so the cursor is re-aligned onto the
    // schedule actually being stored.
    let params = UpdateItemSeriesParams {
        anchor_date: snap_series_anchor(&recurrence, params.anchor_date, tz_offset_minutes)?,
        recurrence,
        ..params
    };
    validate_series_basis(params.item_type, &params.basis, &params.recurrence)?;
    validate_series_priority(params.item_type, params.priority)?;
    let (assigned_to_user_id, rotation_user_ids, points) = resolve_series_assignment(
        projects,
        teams,
        &current.project_id,
        requester_user_id,
        params.item_type,
        params.assigned_to_user_id,
        params.rotation_user_ids,
        params.points,
    )
    .await?;
    // Put the settled cursor on the schedule this edit leaves the series with — see
    // `realigned_cursor`. Run on every save, not only when the anchor/rule changed: it's a
    // no-op for a cursor already on schedule, and it lets a series whose schedule was edited
    // before this existed (cursor stranded at the old time of day) heal by simply being
    // re-saved. Not for a completion-basis series (judged by the *new* basis): there the
    // cursor is the moment of the last completion, deliberately off any anchor-rooted
    // schedule, and the next occurrence is measured from it. Switching *away* from
    // completion-basis does re-align, since that leaves exactly such a cursor behind.
    let new_basis_is_completion = params.basis.as_deref() == Some("COMPLETION");
    let cursor_realignment = match (current.cursor_date, recurrence::parse(&params.recurrence)) {
        (Some(cursor), Ok(rule)) if !new_basis_is_completion => {
            let new_cursor = realigned_cursor(&rule, params.anchor_date, cursor, tz_offset_minutes);
            (new_cursor != Some(cursor)).then_some((cursor, new_cursor))
        }
        _ => None,
    };
    series_repo
        .update_series(
            series_id,
            &ItemSeries {
                id: series_id.to_string(),
                project_id: current.project_id,
                name: params.name,
                description: params.description,
                event_type: params.event_type,
                recurrence: params.recurrence,
                anchor_date: params.anchor_date,
                // itemType joins the rest of this endpoint's full-replace fields at
                // stage 7b — no longer carried over from `current`.
                item_type: params.item_type,
                // Not a settable field of this endpoint — update_series's own SQL leaves
                // the column untouched regardless of what's passed here; carried forward
                // only so this struct literal is complete. A schedule change re-aligns it
                // separately below, via replace_cursor.
                cursor_date: current.cursor_date,
                // basis is a normal round-trip field, same category as recurrence/
                // anchor_date — omitting it does not preserve current.basis.
                basis: params.basis,
                // Same round-trip convention — omitting either clears it, not preserves
                // current.assigned_to_user_id/points. Already re-validated above (a prior
                // admin's points value doesn't survive a non-admin's edit of anything else).
                assigned_to_user_id,
                points,
                priority: params.priority,
            },
        )
        .await?;
    if let Some((cursor, new_cursor)) = cursor_realignment {
        series_repo
            .replace_cursor(series_id, cursor, new_cursor)
            .await?;
    }
    // Same round-trip convention as assigned_to_user_id/points above — a full-replace
    // write regardless of whether rotation_user_ids is empty, so switching a series
    // from rotating back to fixed (or to neither) actually clears its prior members
    // rather than leaving them stranded in the join table.
    series_repo
        .set_rotation_members(series_id, &rotation_user_ids)
        .await?;
    Ok(())
}

pub async fn list_series_for_project(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    project_id: &str,
) -> Result<Vec<ItemSeries>, ItemError> {
    require_project_member(projects, teams, project_id, requester_user_id).await?;
    Ok(series_repo.list_series_for_project(project_id).await?)
}

/// The authored fields of one `ItemSeriesChild` — everything except `id`/`series_id` (both
/// determined by the URL, never the body) and `sort_order` (a position, not a field the
/// editor exposes; see `create_series_child`/`update_series_child` below).
#[derive(Debug, Default)]
pub struct SeriesChildParams {
    pub name: String,
    pub description: Option<String>,
    /// Non-negative — see `ItemSeriesChild::days_before`.
    pub days_before: i32,
    pub priority: Option<i32>,
}

/// Sub-item definitions are gated by project membership *through their series*, the same
/// authority level as `create_series`/`update_series` — a definition is project-scoped content
/// like a template, not a role/points-authority action. Every function below therefore resolves
/// the series first, and the mutating ones additionally check that the named definition actually
/// belongs to it, so a request naming the wrong series 404s rather than acting across series.
fn validate_series_child(series: &ItemSeries, params: &SeriesChildParams) -> Result<(), ItemError> {
    if series.item_type != ItemKind::Task {
        return Err(ItemError::Invalid(
            "sub-items are only valid on a TASK series".to_string(),
        ));
    }
    if params.name.trim().is_empty() {
        return Err(ItemError::Invalid("name is required".to_string()));
    }
    if params.days_before < 0 {
        return Err(ItemError::Invalid(
            "days before cannot be negative".to_string(),
        ));
    }
    validate_series_priority(series.item_type, params.priority)
}

pub async fn list_series_children(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    series_id: &str,
) -> Result<Vec<ItemSeriesChild>, ItemError> {
    let series = series_repo.get_series(series_id).await?;
    require_project_member(projects, teams, &series.project_id, requester_user_id).await?;
    Ok(series_repo.list_series_children(series_id).await?)
}

/// Appends at the end of the authored order. `sort_order` is a plain append counter, never
/// derived from `days_before` — the panel lists definitions in the order they were written, and
/// a later-authored sub-item is free to fall earlier in the lead-time run-up.
pub async fn create_series_child(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    series_id: &str,
    params: SeriesChildParams,
) -> Result<String, ItemError> {
    let series = series_repo.get_series(series_id).await?;
    require_project_member(projects, teams, &series.project_id, requester_user_id).await?;
    validate_series_child(&series, &params)?;
    let sort_order = series_repo
        .list_series_children(series_id)
        .await?
        .iter()
        .map(|c| c.sort_order)
        .max()
        .map_or(0, |max| max + 1);
    Ok(series_repo
        .create_series_child(&ItemSeriesChild {
            id: String::new(),
            series_id: series_id.to_string(),
            name: params.name.trim().to_string(),
            description: params.description,
            days_before: params.days_before,
            priority: params.priority,
            sort_order,
        })
        .await?)
}

/// Full replace of the authored fields, matching `update_series`' own round-trip convention —
/// omitting `description`/`priority` clears them rather than preserving what's stored.
/// `sort_order` is the one exception: it isn't an authored field, so it's carried forward from
/// the current row and an edit never reorders the panel.
///
/// Editing a definition deliberately does **not** touch already-materialized sub-items of past
/// cycles. Those are plain `items` rows by then, structurally children of their occurrence, and
/// rewriting history on an edit would be a much larger action than the panel appears to offer.
pub async fn update_series_child(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    series_id: &str,
    child_id: &str,
    params: SeriesChildParams,
) -> Result<(), ItemError> {
    let series = series_repo.get_series(series_id).await?;
    require_project_member(projects, teams, &series.project_id, requester_user_id).await?;
    let current = series_repo.get_series_child(child_id).await?;
    if current.series_id != series_id {
        return Err(ItemError::NotFound);
    }
    validate_series_child(&series, &params)?;
    series_repo
        .update_series_child(
            child_id,
            &ItemSeriesChild {
                id: child_id.to_string(),
                series_id: series_id.to_string(),
                name: params.name.trim().to_string(),
                description: params.description,
                days_before: params.days_before,
                priority: params.priority,
                sort_order: current.sort_order,
            },
        )
        .await?;
    Ok(())
}

/// Orphan, not cascade — `ItemSeriesRepo::delete_series_child` drops the definition and its
/// `series_child_occurrences` rows but never touches `items`, so an already-materialized
/// sub-item survives as a plain child of its occurrence. Deliberately *not* gated on the series
/// still being Task-typed, unlike create/update: a series' kind is immutable as of 2026-09-05,
/// but a row written before that guard landed could have been flipped to Event with definitions
/// still attached, and those must stay removable rather than being stranded (they are already
/// inert — `fan_out_child_occurrences` skips non-Task series).
pub async fn delete_series_child(
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    series_repo: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    series_id: &str,
    child_id: &str,
) -> Result<(), ItemError> {
    let series = series_repo.get_series(series_id).await?;
    require_project_member(projects, teams, &series.project_id, requester_user_id).await?;
    let current = series_repo.get_series_child(child_id).await?;
    if current.series_id != series_id {
        return Err(ItemError::NotFound);
    }
    series_repo.delete_series_child(child_id).await?;
    Ok(())
}

/// Stage 5 of docs/recurring-events-virtual-occurrences-rough-plan.md, superseded by Stage B
/// of `docs/unify-virtual-materialized-occurrences-plan.md` — every `web_ui` call site that
/// used to call a since-removed `list_virtual_occurrences_for_project_unchecked` (which
/// dropped any date that already had an `item_occurrences` row, materialized or exdate) now
/// calls this instead, so a `Materialized`/`Skipped` date is classified rather than silently
/// excluded. This is the single data source unified (virtual-looks-like-materialized) row/
/// calendar rendering builds on, replacing the old per-screen pattern of querying materialized
/// items and virtual occurrences separately and merging them by hand.
///
/// Returns only `item_id` for a materialized date, not a full `Item` — callers batch-fetch
/// real items via their own existing `list_by_project`/`list_due_by_project` calls rather
/// than this function duplicating that fetch.
///
/// New and not yet called from any `web_ui` code — Stage A is additive only, existing
/// screens are untouched until Stage D wires them onto this instead.
#[derive(Debug, Clone, PartialEq)]
pub enum OccurrenceState {
    Materialized { item_id: String },
    Skipped,
    Virtual,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectOccurrence {
    pub series_id: String,
    pub series_name: String,
    pub item_type: ItemKind,
    pub event_type: Option<String>,
    pub occurrence_date: DateTime<Utc>,
    pub is_current: bool,
    pub assigned_to_user_id: Option<String>,
    pub assigned_to_user_name: Option<String>,
    pub state: OccurrenceState,
    /// `true` for a Task-typed series, `false` for an Event-typed one — mirrors
    /// `get_or_materialize_occurrence`'s own due_date-vs-scheduled_date choice, so a
    /// still-virtual occurrence's row renders its date the same way a materialized one from
    /// the same series would (💀 due-date vs 📅 scheduled-date icon/overdue styling), instead
    /// of every virtual row rendering as a generic undated "Due:" label. Sourced from
    /// `item_type` directly rather than `basis`: a Task series has had no scheduled-date
    /// alternative since `"DUE_DATE"` was retired (`ItemSeries::basis`'s doc comment), so
    /// this is no longer basis-dependent.
    pub is_due_date_basis: bool,
    /// The series' own `priority` — sourced here (not re-derived by callers) so a
    /// still-virtual/skipped occurrence sorts alongside real items the same way its
    /// eventual materialization would. See root CLAUDE.md's Priority section.
    pub priority: Option<i32>,
}

impl ProjectOccurrence {
    pub fn is_skipped(&self) -> bool {
        matches!(self.state, OccurrenceState::Skipped)
    }

    pub fn due_date(&self) -> Option<DateTime<Utc>> {
        //only a task occurrence can have a due date
        match self.item_type {
            ItemKind::Task => Some(self.occurrence_date),
            _ => None,
        }
    }

    /// `GET`s the no-side-effect read-only view for a still-virtual/skipped occurrence (see
    /// `project_item_series::handlers::project_item_series_occurrence_detail_page`), and is
    /// the base path every mutation route below nests under. The name predates Stage C, which
    /// changed the `GET` itself to no longer materialize on load — kept for the URL segment
    /// stability, not because a plain `GET` here still creates anything.
    pub fn materialize_url(&self, project_id: &str) -> String {
        format!(
            "/web/projects/{project_id}/series/{}/occurrences/{}",
            self.series_id,
            self.occurrence_date.timestamp(),
        )
    }

    pub fn skip_url(&self, project_id: &str) -> String {
        format!("{}/skip", self.materialize_url(project_id))
    }

    pub fn unskip_url(&self, project_id: &str) -> String {
        format!("{}/unskip", self.materialize_url(project_id))
    }

    /// The "Skip to next" row-actions-menu target — series-scoped (no occurrence timestamp),
    /// since `skip_to_next_occurrence` always acts on whatever the series' *actual* current
    /// occurrence is, not whatever date this particular row was rendered with.
    pub fn skip_to_next_url(&self, project_id: &str) -> String {
        format!(
            "/web/projects/{project_id}/series/{}/skip-to-next",
            self.series_id
        )
    }

    /// Row-checkbox target for a still-virtual/skipped Task occurrence — materializes and
    /// completes in one POST (`complete_project_item_series_occurrence_form`), the same
    /// composition `update_project_task_series_occurrence_form` already uses for the detail
    /// page's checkbox. Meaningless for an Event-typed series (no completion concept) — never
    /// rendered there.
    pub fn complete_url(&self, project_id: &str) -> String {
        format!("{}/complete", self.materialize_url(project_id))
    }

    /// Row-actions-menu "Edit" target for a still-virtual/skipped Task occurrence — the no-
    /// side-effect edit form (`project_item_series_occurrence_edit_page`), prefilled from the
    /// series rather than a real `Item`. Docs/issues_and_features.md's "all row actions should
    /// be available and will auto-materialize a virtual row if taken" item: this exposes the
    /// same edit form the Details dialog's own Edit button already links to, directly from the
    /// row's "⋮" menu, so a full round trip through Details is no longer required just to edit.
    pub fn edit_url(&self, project_id: &str) -> String {
        format!("{}/edit", self.materialize_url(project_id))
    }

    /// Row-actions-menu "Add sub-item" target — `GET` opens a materialize-on-save dialog
    /// (`get_project_task_series_occurrence_add_child_dialog`), whose form posts to this same
    /// path (`create_project_task_series_occurrence_child_form`, already existed but had no UI
    /// entry point before this). Task-typed series only, mirroring `complete_url`.
    pub fn add_task_child_url(&self, project_id: &str) -> String {
        format!("{}/task-children", self.materialize_url(project_id))
    }
}

/// Skip-button URL for an already-materialized series occurrence's own item row — Tasks and
/// Events list rows both need this, since `skip_or_delete_series_occurrence` already works
/// identically whether `occurrence_date` is still virtual or already materialized (see its doc
/// comment): it deletes the item first, then marks exdate. Uses the occurrence's true stored
/// date via the `item_occurrences` reverse lookup rather than `item.due_date()`/
/// `scheduled_date()`, which can drift from it after a plain edit of the materialized item —
/// using a stale date here would silently target the wrong `(series_id, occurrence_date)` row.
/// `None` for an item never materialized from a series.
pub async fn skip_url_for_item(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    item: &Item,
    project_id: &str,
) -> Result<Option<String>, ItemError> {
    let Some(series_id) = item.series_id() else {
        return Ok(None);
    };
    let occurrence = series_repo.find_occurrence_by_item_id(&item.id).await?;
    Ok(occurrence.map(|o| {
        format!(
            "/web/projects/{project_id}/series/{series_id}/occurrences/{}/skip",
            o.occurrence_date.timestamp(),
        )
    }))
}

/// "Skip to next" row-actions-menu URL for an already-materialized series occurrence's own item
/// row — the materialized counterpart to `ProjectOccurrence::skip_to_next_url`. Unlike
/// `skip_url_for_item`, this re-derives `is_current`/overdue itself: an already-materialized
/// `Item` carries no `ProjectOccurrence` to read those off, and `skip_to_next_occurrence` is
/// meaningless (and hidden) for anything but the series' actual current, overdue occurrence —
/// same gating as the still-virtual row's own button. `None` for a non-Task item, an item never
/// materialized from a series, a non-current occurrence, or a series that's already caught up.
///
/// Checks for an `item_occurrences` row *before* ever calling `get_series`, deliberately in that
/// order: `delete_series` orphans an already-materialized item (CLAUDE.md's Item series
/// section — "orphan, not cascade") but unconditionally drops that series' own
/// `item_occurrences` rows in the same transaction, so a historical item whose series has since
/// been deleted always fails this lookup first. Calling `get_series` unconditionally instead
/// (an earlier version of this function did) means `ItemError::NotFound` propagates via `?` and
/// 404s the *entire* Tasks list for any project with even one such item — exactly the kind of
/// completed, long-lived item a real project accumulates over time but a small/fresh dev
/// database never has occasion to.
pub async fn skip_to_next_url_for_item(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    item: &Item,
    project_id: &str,
    tz_offset_minutes: i32,
) -> Result<Option<String>, ItemError> {
    let (Some(series_id), ItemKind::Task) = (item.series_id(), item.kind()) else {
        return Ok(None);
    };
    let Some(occurrence) = series_repo.find_occurrence_by_item_id(&item.id).await? else {
        return Ok(None);
    };
    let series = series_repo.get_series(&series_id).await?;
    let rule = recurrence::parse(&series.recurrence).map_err(ItemError::Invalid)?;
    let current = current_occurrence_date(&series, &rule, tz_offset_minutes);
    let is_current = occurrence.occurrence_date == current;
    Ok((is_current && current < Utc::now())
        .then(|| format!("/web/projects/{project_id}/series/{series_id}/skip-to-next")))
}

/// True when `item` is a materialized *sub-item* of a series occurrence — i.e. a
/// `series_child_occurrences` row points at it.
///
/// Exists for the row/detail Delete affordance, which reads "Reset" rather than "Delete" for
/// anything a delete would merely un-materialize: the definition survives, so the row is
/// recomputed as virtual on the next render and reappears (decision 6 of the sub-items plan).
/// Its top-level counterpart needs no query of its own — `skip_url_for_item` already resolves
/// exactly the same predicate for a materialized *occurrence*, so callers there read
/// `skip_url.is_some()` instead of asking twice.
///
/// Costs nothing for a top-level item (a series occurrence is always top-level, so a sub-item
/// always has a parent) and one indexed lookup for a child.
pub async fn is_materialized_sub_item(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    item: &Item,
) -> Result<bool, ItemError> {
    if item.parent_item_id().is_none() {
        return Ok(false);
    }
    Ok(series_repo
        .find_child_occurrence_by_item_id(&item.id)
        .await?
        .is_some())
}

pub async fn list_occurrence_states_for_project(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    users: &Arc<dyn UserRepo>,
    project_id: &str,
    range_start: DateTime<Utc>,
    range_end: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Result<Vec<ProjectOccurrence>, ItemError> {
    let now = Utc::now();
    let all_series = series_repo.list_series_for_project(project_id).await?;
    let mut result = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    for series in &all_series {
        let Ok(rule) = recurrence::parse(&series.recurrence) else {
            continue;
        };
        // Stage 2 of docs/assignment-rotation-plan.md: a rotating series (no fixed
        // assignee, but has rotation members) can't resolve one assignee/name for the
        // whole series up front — each occurrence's assignee depends on its own
        // calendar position, so that resolution moves inside the per-date loop below.
        // Only queried on the "no fixed assignee" path, same as
        // `resolve_occurrence_assignee`.
        let rotation_members = if series.assigned_to_user_id.is_none() {
            series_repo.list_rotation_members(&series.id).await?
        } else {
            Vec::new()
        };

        // Stage 10 gap 1: the predicted list is normally rooted at the series' own
        // anchor_date, but for a completion-basis Task series that drifts silently wrong
        // after the first off-schedule settlement — rooting at current_occurrence_date
        // instead self-corrects every render, since nothing here is cached.
        let current_date = current_occurrence_date(series, &rule, tz_offset_minutes);
        let root_date = if series.item_type == ItemKind::Task && is_completion_basis(series) {
            current_date
        } else {
            series.anchor_date
        };
        let mut candidates = recurrence::occurrences_between(
            &rule,
            root_date,
            range_start,
            range_end,
            tz_offset_minutes,
        );
        let current_outside_window = series.item_type == ItemKind::Task
            && !(range_start..=range_end).contains(&current_date);
        if current_outside_window {
            candidates.push(current_date);
        }
        if candidates.is_empty() {
            continue;
        }
        let query_start = range_start.min(current_date);
        let query_end = range_end.max(current_date);
        let existing = series_repo
            .list_occurrences_between(&series.id, query_start, query_end)
            .await?;
        let existing_by_ts: HashMap<i64, &ItemOccurrence> = existing
            .iter()
            .map(|o| (o.occurrence_date.timestamp(), o))
            .collect();
        for date in candidates {
            let is_current = series.item_type == ItemKind::Task && date == current_date;
            let existing_occ = existing_by_ts.get(&date.timestamp());
            // The same past-date clamp Stage 9 introduced (Task-typed occurrences before
            // `now` are dropped, with the series' own current occurrence exempted), but a
            // past date that's already settled (materialized or skipped) is real state and
            // still surfaces — only a purely virtual past date (nothing ever happened) is
            // dropped, since it was never actionable and is not history.
            if series.item_type == ItemKind::Task
                && date < now
                && !is_current
                && existing_occ.is_none()
            {
                continue;
            }
            let state = match existing_occ {
                Some(occ) if occ.is_exdate => OccurrenceState::Skipped,
                // ItemOccurrence's invariant (see its own doc comment): the only two writes
                // into this table never produce (item_id: None, is_exdate: false), so a
                // non-exdate row always has an item_id.
                Some(occ) => OccurrenceState::Materialized {
                    item_id: occ.item_id.clone().unwrap_or_default(),
                },
                None => OccurrenceState::Virtual,
            };
            // Fixed assignee if the series has one; otherwise, for a rotating series,
            // whichever member is up for this occurrence's own calendar position — the
            // index is always measured from `series.anchor_date`, per
            // `resolve_occurrence_assignee`, not `root_date` (which can be
            // `current_date` for a completion-basis series).
            let occurrence_assignee = if let Some(user_id) = &series.assigned_to_user_id {
                Some(user_id.clone())
            } else if !rotation_members.is_empty() {
                let index = occurrence_index(&rule, series.anchor_date, date, tz_offset_minutes);
                rotation_assignee(&rotation_members, index).cloned()
            } else {
                None
            };
            // Full "First Last" name, matching `project_tasks::names_for`'s own format — a
            // materialized occurrence's assignee is resolved through that map, so a still-
            // virtual/skipped occurrence rendering only a first name here was exactly the kind
            // of drift docs/issues_and_features.md's "Virtual rows look different from
            // materialized ones" item called out.
            let occurrence_assignee_name = match &occurrence_assignee {
                None => None,
                Some(user_id) => match names.get(user_id) {
                    Some(name) => Some(name.clone()),
                    None => {
                        let user = users
                            .get(user_id)
                            .await
                            .map_err(|_| ItemError::Internal("error fetching user".to_string()))?;
                        let full_name = format!("{} {}", user.first_name, user.last_name);
                        names.insert(user_id.clone(), full_name.clone());
                        Some(full_name)
                    }
                },
            };
            result.push(ProjectOccurrence {
                series_id: series.id.clone(),
                series_name: series.name.clone(),
                item_type: series.item_type,
                event_type: series.event_type.clone(),
                occurrence_date: date,
                is_current,
                assigned_to_user_id: occurrence_assignee,
                assigned_to_user_name: occurrence_assignee_name,
                state,
                is_due_date_basis: series.item_type == ItemKind::Task,
                priority: series.priority,
            });
        }
    }
    Ok(result)
}

/// One sub-item's state for one parent cycle, ready to render.
///
/// Deliberately a **separate type** from `ProjectOccurrence` rather than a variant of it. The
/// reverted first attempt made sub-items child series, which meant a sub-item's `occurrence_date`
/// was its parent's cycle date while its displayed date was offset-shifted from it — so
/// `ProjectOccurrence` grew a second `display_date` field and every template reading
/// `occurrence_date` became ambiguous. Keeping the two dates on their own type with their own
/// names (`parent_occurrence_date` is the identity, `date` is what's shown) means
/// `ProjectOccurrence::occurrence_date` still means exactly what it always did.
///
/// Two states only, hence a plain `Option<String>` rather than the three-variant
/// `OccurrenceState`: `None` is virtual, `Some` is materialized. `Skipped` is unreachable for a
/// sub-item — there is no Skip.
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesChildOccurrenceView {
    pub child_id: String,
    pub child_name: String,
    pub description: Option<String>,
    pub series_id: String,
    pub series_name: String,
    /// The parent series' cycle date — the identity/lookup key, never displayed.
    pub parent_occurrence_date: DateTime<Utc>,
    /// `days_before` days before `parent_occurrence_date` — what the user sees, what buckets
    /// this row on a calendar, and what lands on `due_date` at materialization.
    pub date: DateTime<Utc>,
    /// The definition's own lead time, non-negative. Carried through (rather than left implicit
    /// in `date`) so a still-virtual row can render the same "-30d" offset badge its
    /// materialized counterpart gets from `due_offset_days` — see
    /// `web_ui::project_tasks::templates::offset_label_for_days`.
    pub days_before: i32,
    pub priority: Option<i32>,
    /// The definition's authored position, so callers can render sub-items of one cycle in the
    /// order they were written rather than by date.
    pub sort_order: i32,
    /// `Some` = materialized, `None` = still virtual.
    pub item_id: Option<String>,
}

impl SeriesChildOccurrenceView {
    /// This row's own composite id, mirroring `ProjectTaskVirtualRow::row_id`'s
    /// `{series_id}:{occurrence_ts}` convention for a still-virtual parent occurrence — with a
    /// `child:` prefix, because the two share one id space. The Tasks list's row-selection JS
    /// (`base.html`'s `activateRow`/`selectOnly`) treats every `[role="row"]` alike and feeds
    /// whatever id it finds into a batch action, so `handlers::parse_virtual_row_id` has to be
    /// able to tell a virtual sub-item apart from a virtual occurrence and materialize the right
    /// one. A real item id is a bare UUID and a definition id is too, so the literal prefix (not
    /// a segment count) is what makes the three unambiguous.
    pub fn row_id(&self) -> String {
        format!(
            "child:{}:{}",
            self.child_id,
            self.parent_occurrence_date.timestamp()
        )
    }

    /// `GET` renders the no-side-effect read-only dialog; `PUT` materializes this sub-item and
    /// applies the edit in one step (`handlers::update_project_task_series_child_occurrence_form`).
    /// Neither shape materializes on a plain view — the `POST`-to-materialize this route briefly
    /// carried in Stage 5 was the feature's one materialize-on-touch and has been removed.
    pub fn detail_url(&self, project_id: &str) -> String {
        format!(
            "/web/projects/{project_id}/series/{}/occurrences/{}/children/{}",
            self.series_id,
            self.parent_occurrence_date.timestamp(),
            self.child_id,
        )
    }

    /// The edit form for this still-virtual sub-item — prefilled from the definition plus the
    /// computed lead date, with no item involved, exactly as `ProjectOccurrence::edit_url`'s
    /// parent-occurrence counterpart is prefilled from the series plus the cycle date. `GET` has
    /// no side effect; saving goes to `detail_url`'s `PUT`.
    pub fn edit_url(&self, project_id: &str) -> String {
        format!("{}/edit", self.detail_url(project_id))
    }

    /// Materializes this sub-item (and, as an internal step, its parent occurrence) and
    /// completes it in one POST — the sub-item counterpart of `ProjectOccurrence::complete_url`.
    pub fn complete_url(&self, project_id: &str) -> String {
        format!("{}/complete", self.detail_url(project_id))
    }
}

/// The longest lead time any sub-item definition in `project_id` carries, in days (0 when the
/// project has no sub-items at all).
///
/// Exists for the calendar screens, which bucket a sub-item row on the sub-item's *own* date
/// while `fan_out_child_occurrences` derives it from the parent cycle. A sub-item shown on the
/// 1st can belong to an occurrence 30 days later, so a calendar that only queried occurrences
/// inside its own visible range would silently miss exactly the lead-time rows this whole
/// feature exists to surface. Callers widen their occurrence query by this much; occurrences
/// that fall outside the visible range then bucket onto days nothing renders, which is harmless.
///
/// Costs one query per Task series in the project. Deliberately not folded into
/// `fan_out_child_occurrences` (which re-reads the same definitions): that function takes
/// occurrences that have *already* been computed, so by the time it runs the range decision has
/// been made. A single `MAX(days_before)`-style repo query would collapse both, and is the
/// obvious optimization if these screens ever show up in a profile — tracked in
/// `docs/issues_and_features.md` so it doesn't sit only here.
pub async fn max_child_lead_days(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    project_id: &str,
) -> Result<i32, ItemError> {
    let mut max = 0;
    for series in series_repo.list_series_for_project(project_id).await? {
        if series.item_type != ItemKind::Task {
            continue;
        }
        for child in series_repo.list_series_children(&series.id).await? {
            max = max.max(child.days_before);
        }
    }
    Ok(max)
}

/// Expands already-computed parent occurrences into their sub-item rows — the fan-out that makes
/// lead-time sub-items visible *without* materializing anything (decision 2 of the plan: virtual
/// rows render alongside real ones, materialization happens only when a change is persisted).
///
/// Takes `&[ProjectOccurrence]` rather than re-deriving occurrences itself, so
/// `list_occurrence_states_for_project`'s signature and all six of its call sites are untouched
/// — a caller that wants sub-items makes one extra call with what it already has.
///
/// Skipped parent cycles produce nothing: a skipped occurrence never materializes, so its
/// preparation work is moot. Non-Task series are skipped without even querying — an Event can
/// never have children, so it can never have sub-item definitions.
///
/// Costs one definition query plus one occurrence-state query per distinct series, not per cycle.
pub async fn fan_out_child_occurrences(
    series_repo: &Arc<dyn ItemSeriesRepo>,
    occurrences: &[ProjectOccurrence],
    tz_offset_minutes: i32,
) -> Result<Vec<SeriesChildOccurrenceView>, ItemError> {
    // Grouped in first-appearance order rather than through a `HashMap`'s own iteration order,
    // so the output is deterministic for a given input.
    let mut order: Vec<&str> = Vec::new();
    let mut by_series: HashMap<&str, Vec<&ProjectOccurrence>> = HashMap::new();
    for occurrence in occurrences {
        if occurrence.is_skipped() || occurrence.item_type != ItemKind::Task {
            continue;
        }
        let entry = by_series.entry(occurrence.series_id.as_str()).or_default();
        if entry.is_empty() {
            order.push(occurrence.series_id.as_str());
        }
        entry.push(occurrence);
    }

    let mut result = Vec::new();
    for series_id in order {
        let cycles = &by_series[series_id];
        let children = series_repo.list_series_children(series_id).await?;
        if children.is_empty() {
            continue;
        }
        // `cycles` is non-empty by construction — a series id only enters `order` when its
        // first occurrence is pushed.
        let range_start = cycles.iter().map(|c| c.occurrence_date).min().unwrap();
        let range_end = cycles.iter().map(|c| c.occurrence_date).max().unwrap();
        let materialized = series_repo
            .list_child_occurrences_for_series(series_id, range_start, range_end)
            .await?;
        let by_key: HashMap<(&str, i64), &SeriesChildOccurrence> = materialized
            .iter()
            .map(|o| ((o.child_id.as_str(), o.occurrence_date.timestamp()), o))
            .collect();

        for cycle in cycles {
            for child in &children {
                result.push(SeriesChildOccurrenceView {
                    child_id: child.id.clone(),
                    child_name: child.name.clone(),
                    description: child.description.clone(),
                    series_id: cycle.series_id.clone(),
                    series_name: cycle.series_name.clone(),
                    parent_occurrence_date: cycle.occurrence_date,
                    date: child_occurrence_date(
                        cycle.occurrence_date,
                        child.days_before,
                        tz_offset_minutes,
                    ),
                    days_before: child.days_before,
                    priority: child.priority,
                    sort_order: child.sort_order,
                    item_id: by_key
                        .get(&(child.id.as_str(), cycle.occurrence_date.timestamp()))
                        .map(|o| o.item_id.clone()),
                });
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::item::{ItemType, TaskItem};
    use crate::domain::item_series::ItemSeries;
    use crate::domain::project::Project;
    use crate::storage::sqlite::{
        MockItemDependencyRepo, MockItemRepo, MockItemSeriesRepo, MockProjectRepo,
        MockReminderRepo, MockTeamRepo, MockUserRepo, RepoError,
    };

    /// `get_or_materialize_occurrence`/`skip_or_delete_series_occurrence` both resync/clear
    /// reminders as part of the `project_items::create_project_item`/`delete_project_item`
    /// funnel they delegate into — a harmless no-op stub for tests that don't care about
    /// reminder rows.
    fn no_op_reminders() -> Arc<dyn ReminderRepo> {
        let mut mock = MockReminderRepo::new();
        mock.expect_sync_auto_reminders()
            .returning(|_, _, _, _| Ok(()));
        mock.expect_delete_for_item().returning(|_| Ok(()));
        Arc::new(mock)
    }

    fn no_op_item_dependencies() -> Arc<dyn ItemDependencyRepo> {
        let mut mock = MockItemDependencyRepo::new();
        mock.expect_delete_for_item().returning(|_| Ok(()));
        Arc::new(mock)
    }

    fn series(project_id: &str) -> ItemSeries {
        ItemSeries {
            id: "s1".to_string(),
            project_id: project_id.to_string(),
            name: "Standup".to_string(),
            description: None,
            event_type: None,
            // A genuinely parseable pattern (recurrence::parse has no "every weekday" form —
            // only specific weekday names like "every monday") — most callers of this helper
            // never parse it, but Stage 9's current_occurrence_date tests do.
            recurrence: "every 7 days".to_string(),
            anchor_date: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            item_type: ItemKind::Event,
            cursor_date: None,
            basis: None,
            assigned_to_user_id: None,
            points: None,
            priority: None,
        }
    }

    fn personal_project() -> Project {
        Project {
            id: "p1".to_string(),
            name: "Personal".to_string(),
            owner_user_id: "owner1".to_string(),
            team_id: None,
        }
    }

    fn shared_project() -> Project {
        Project {
            id: "p1".to_string(),
            name: "Shared".to_string(),
            owner_user_id: "owner1".to_string(),
            team_id: Some("team1".to_string()),
        }
    }

    fn occurrence_date() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_500_000, 0).unwrap()
    }

    #[test]
    fn occurrence_index_computes_zero_based_position_in_the_sequence() {
        let rule = recurrence::parse("every 7 days").unwrap();
        let anchor = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        assert_eq!(occurrence_index(&rule, anchor, anchor, 0), 0);
        assert_eq!(
            occurrence_index(&rule, anchor, anchor + chrono::Duration::days(7), 0),
            1
        );
        assert_eq!(
            occurrence_index(&rule, anchor, anchor + chrono::Duration::days(21), 0),
            3
        );
    }

    #[test]
    fn rotation_assignee_cycles_through_the_list() {
        let rotation = vec!["alice".to_string(), "bob".to_string(), "carol".to_string()];
        assert_eq!(rotation_assignee(&rotation, 0), Some(&"alice".to_string()));
        assert_eq!(rotation_assignee(&rotation, 1), Some(&"bob".to_string()));
        assert_eq!(rotation_assignee(&rotation, 2), Some(&"carol".to_string()));
        // Wraps back around past the end of the list.
        assert_eq!(rotation_assignee(&rotation, 3), Some(&"alice".to_string()));
        assert_eq!(rotation_assignee(&rotation, 4), Some(&"bob".to_string()));
    }

    #[test]
    fn rotation_assignee_is_none_for_an_empty_rotation() {
        assert_eq!(rotation_assignee(&[], 0), None);
    }

    #[tokio::test]
    async fn returns_existing_item_when_already_materialized() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_get_occurrence().returning(|_, date| {
            Ok(Some(ItemOccurrence {
                series_id: "s1".to_string(),
                occurrence_date: date,
                item_id: Some("existing-item".to_string()),
                is_exdate: false,
            }))
        });
        series_mock.expect_record_materialized_occurrence().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let mut items_mock = MockItemRepo::new();
        items_mock.expect_create().times(0);
        items_mock
            .expect_get_by_project()
            .withf(|project_id: &str, item_id: &str| {
                project_id == "p1" && item_id == "existing-item"
            })
            .returning(|_, _| Ok(Item::new_project_item("p1", "Standup")));
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);

        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let item = get_or_materialize_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "s1",
            occurrence_date(),
            0,
        )
        .await
        .expect("should return existing materialized item");

        assert_eq!(item.name, "Standup");
    }

    #[tokio::test]
    async fn rejects_materializing_a_skipped_occurrence() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_get_occurrence().returning(|_, date| {
            Ok(Some(ItemOccurrence {
                series_id: "s1".to_string(),
                occurrence_date: date,
                item_id: None,
                is_exdate: true,
            }))
        });
        series_mock.expect_record_materialized_occurrence().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let mut items_mock = MockItemRepo::new();
        items_mock.expect_create().times(0);
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);

        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = get_or_materialize_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "s1",
            occurrence_date(),
            0,
        )
        .await;

        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn materializes_a_new_event_when_no_occurrence_row_exists() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(Vec::new()));
        series_mock
            .expect_record_materialized_occurrence()
            .withf(|series_id: &str, _date, item_id: &str| {
                series_id == "s1" && item_id == "new-item-id"
            })
            .times(1)
            .returning(|_, _, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        projects_mock
            .expect_find_personal_project()
            .returning(|_| Ok(None));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let mut items_mock = MockItemRepo::new();
        items_mock
            .expect_create()
            .withf(|item: &Item| {
                item.kind() == ItemKind::Event
                    && item.scheduled_date() == Some(occurrence_date())
                    && item.has_scheduled_time()
                    && item.series_id() == Some("s1".to_string())
            })
            .times(1)
            .returning(|_| Ok("new-item-id".to_string()));
        items_mock
            .expect_get_by_project()
            .withf(|project_id: &str, item_id: &str| project_id == "p1" && item_id == "new-item-id")
            .returning(|_, _| Ok(Item::new_project_item("p1", "Standup")));
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);

        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let item = get_or_materialize_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "s1",
            occurrence_date(),
            0,
        )
        .await
        .expect("should materialize a new occurrence");

        assert_eq!(item.name, "Standup");
    }

    /// The `other` arm of the kind dispatch Stage 6 of docs/archived/typed-item-params-plan.md
    /// introduced. `validate_series_item_type` restricts a series to Task/Event and the kind is
    /// immutable after creation, so this is only reachable from a corrupt row — but a typed
    /// input has to decide *something* for the other two kinds, and an error naming the problem
    /// beats defaulting to Task and silently materializing the wrong kind of item.
    #[tokio::test]
    async fn refuses_to_materialize_an_occurrence_of_a_non_task_non_event_series() {
        let mut simple_series = series("p1");
        simple_series.item_type = ItemKind::Simple;
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(simple_series.clone()));
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(Vec::new()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        // Nothing is created — the rejection happens before the repo is touched.
        let repo: Arc<dyn ItemRepo> = Arc::new(MockItemRepo::new());
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let err = get_or_materialize_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "s1",
            occurrence_date(),
            0,
        )
        .await
        .expect_err("a Simple series has no occurrence shape to materialize");
        assert!(matches!(err, ItemError::Invalid(msg) if msg.contains("cannot materialize")));
    }

    #[tokio::test]
    async fn materializes_a_task_series_occurrence_onto_due_date_not_scheduled_date() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(Vec::new()));
        series_mock
            .expect_record_materialized_occurrence()
            .times(1)
            .returning(|_, _, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        projects_mock
            .expect_find_personal_project()
            .returning(|_| Ok(None));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let mut items_mock = MockItemRepo::new();
        items_mock
            .expect_create()
            .withf(|item: &Item| {
                item.due_date() == Some(occurrence_date())
                    && item.scheduled_date().is_none()
                    && item.has_due_time()
            })
            .times(1)
            .returning(|_| Ok("new-item-id".to_string()));
        items_mock
            .expect_get_by_project()
            .returning(|_, _| Ok(Item::new_project_item("p1", "Standup")));
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);

        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let item = get_or_materialize_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "s1",
            occurrence_date(),
            0,
        )
        .await
        .expect("should materialize a task series occurrence");

        assert_eq!(item.name, "Standup");
    }

    #[tokio::test]
    async fn materializes_a_task_when_series_is_task_typed() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(Vec::new()));
        series_mock
            .expect_record_materialized_occurrence()
            .times(1)
            .returning(|_, _, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        projects_mock
            .expect_find_personal_project()
            .returning(|_| Ok(None));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let mut items_mock = MockItemRepo::new();
        items_mock
            .expect_create()
            .withf(|item: &Item| item.kind() == ItemKind::Task)
            .times(1)
            .returning(|_| Ok("new-item-id".to_string()));
        items_mock
            .expect_get_by_project()
            .returning(|_, _| Ok(Item::new_project_item("p1", "Standup")));
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);

        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let item = get_or_materialize_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "s1",
            occurrence_date(),
            0,
        )
        .await
        .expect("should materialize a task occurrence");

        assert_eq!(item.name, "Standup");
    }

    #[tokio::test]
    async fn propagates_not_found_for_unknown_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Err(RepoError::NotFound));
        series_mock.expect_get_occurrence().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let repo: Arc<dyn ItemRepo> = Arc::new(MockItemRepo::new());
        let projects: Arc<dyn ProjectRepo> = Arc::new(MockProjectRepo::new());
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = get_or_materialize_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "bogus",
            occurrence_date(),
            0,
        )
        .await;

        assert!(matches!(result, Err(ItemError::NotFound)));
    }

    #[tokio::test]
    async fn rejects_non_member_on_personal_project() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(Vec::new()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let repo: Arc<dyn ItemRepo> = Arc::new(MockItemRepo::new());
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = get_or_materialize_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "not-the-owner",
            "s1",
            occurrence_date(),
            0,
        )
        .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn materializes_on_a_team_backed_project_too() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(Vec::new()));
        series_mock
            .expect_record_materialized_occurrence()
            .times(1)
            .returning(|_, _, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(shared_project()));
        projects_mock
            .expect_member_role()
            .returning(|_, _| Ok(Some(crate::domain::team::TeamRole::Member)));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let mut items_mock = MockItemRepo::new();
        items_mock
            .expect_create()
            .withf(|item: &Item| item.project_id.as_deref() == Some("p1") && item.user_id.is_none())
            .times(1)
            .returning(|_| Ok("new-item-id".to_string()));
        items_mock
            .expect_get_by_project()
            .returning(|_, _| Ok(Item::new_project_item("p1", "Standup")));
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);

        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let item = get_or_materialize_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "member1",
            "s1",
            occurrence_date(),
            0,
        )
        .await
        .expect("should materialize on a team-backed project");

        assert_eq!(item.name, "Standup");
    }

    #[tokio::test]
    async fn skip_occurrence_marks_exdate_after_confirming_series_exists() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_mark_exdate()
            .withf(|series_id: &str, _date| series_id == "s1")
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        skip_occurrence(&series_repo, "s1", occurrence_date(), 0)
            .await
            .expect("should mark the occurrence as skipped");
    }

    #[tokio::test]
    async fn skip_occurrence_does_not_advance_cursor_for_an_event_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_mark_exdate().returning(|_, _| Ok(()));
        series_mock.expect_advance_cursor().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        skip_occurrence(&series_repo, "s1", occurrence_date(), 0)
            .await
            .expect("should mark the occurrence as skipped");
    }

    #[tokio::test]
    async fn skip_occurrence_advances_cursor_for_a_task_series() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        // A fresh series' current occurrence is its own anchor_date (cursor_date: None) —
        // set the anchor to the date this test skips, so it's the current occurrence and
        // require_current_occurrence lets it through.
        task_series.anchor_date = occurrence_date();
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        // No exdate row at the current date to self-heal past (2026-08-16 fix).
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock.expect_mark_exdate().returning(|_, _| Ok(()));
        series_mock
            .expect_advance_cursor()
            .withf(|series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && *date == occurrence_date()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        skip_occurrence(&series_repo, "s1", occurrence_date(), 0)
            .await
            .expect("should mark the occurrence as skipped and advance the cursor");
    }

    #[tokio::test]
    async fn skip_occurrence_advances_cursor_to_now_for_a_completion_basis_series() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        task_series.basis = Some("COMPLETION".to_string());
        task_series.anchor_date = occurrence_date();
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        // No exdate row at the current date to self-heal past (2026-08-16 fix).
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock.expect_mark_exdate().returning(|_, _| Ok(()));
        series_mock
            .expect_advance_cursor()
            .withf(|series_id: &str, date: &DateTime<Utc>| {
                // occurrence_date() is well in the past (a fixed test timestamp), so a
                // completion-basis skip should advance to something close to "now," not
                // that nominal date — assert a generous tolerance rather than exact
                // equality, since Utc::now() can't be pinned in a unit test.
                series_id == "s1" && (Utc::now() - *date).num_seconds().abs() < 30
            })
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        skip_occurrence(&series_repo, "s1", occurrence_date(), 0)
            .await
            .expect("should advance the cursor to roughly now");
    }

    #[tokio::test]
    async fn skip_occurrence_rejects_a_non_current_task_series_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        // anchor_date stays the default (not occurrence_date()), so occurrence_date()
        // is not the series' current occurrence.
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        // No exdate row at the (actual) current date to self-heal past (2026-08-16 fix).
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock.expect_mark_exdate().times(0);
        series_mock.expect_advance_cursor().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let result = skip_occurrence(&series_repo, "s1", occurrence_date(), 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn skip_to_next_occurrence_rejects_an_event_typed_series() {
        // `series("p1")` defaults to `ItemKind::Event` — no cursor/current concept, so
        // this should reject outright without touching mark_exdate/advance_cursor at all
        // (no expectations set for either, so any call to them would panic).
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let repo: Arc<dyn ItemRepo> = Arc::new(MockItemRepo::new());
        let projects: Arc<dyn ProjectRepo> = Arc::new(MockProjectRepo::new());
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = skip_to_next_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            &no_op_item_dependencies(),
            "member1",
            "s1",
            0,
        )
        .await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn skip_to_next_occurrence_is_a_no_op_when_already_caught_up() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        // `current_occurrence_date` with `cursor_date: None` is the anchor itself — set it
        // comfortably in the future so the series is already caught up.
        task_series.anchor_date = Utc::now() + Duration::days(1);
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock.expect_mark_exdate().times(0);
        series_mock.expect_advance_cursor().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let repo: Arc<dyn ItemRepo> = Arc::new(MockItemRepo::new());
        let projects: Arc<dyn ProjectRepo> = Arc::new(MockProjectRepo::new());
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        skip_to_next_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            &no_op_item_dependencies(),
            "member1",
            "s1",
            0,
        )
        .await
        .expect("an already-caught-up series should be a no-op, not an error");
    }

    #[tokio::test]
    async fn skip_to_next_occurrence_settles_one_occurrence_and_fast_forwards_the_cursor() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        // Deep in the past relative to "now" at test-run time, so this series is many
        // cycles behind schedule — exactly the backlog this action exists to catch up.
        task_series.anchor_date = occurrence_date();
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        // No materialized item and no exdate row at the current date — purely virtual, so
        // `skip_or_delete_series_occurrence` never calls into `delete_project_item`, and
        // `require_current_occurrence`'s self-heal loop breaks immediately.
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_mark_exdate()
            .withf(|series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && *date == occurrence_date()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        // Mirrors the implementation's own fast-forward math as this test's oracle — the one
        // genuinely new computation this feature adds, see `skip_to_next_occurrence`'s doc
        // comment.
        let rule = recurrence::parse("every 7 days").unwrap();
        let mut probe = recurrence::advance_once(&rule, occurrence_date(), 0);
        let mut expected_fast_forward_target = occurrence_date();
        while probe < Utc::now() {
            expected_fast_forward_target = probe;
            probe = recurrence::advance_once(&rule, probe, 0);
        }
        series_mock
            .expect_advance_cursor()
            .withf(move |series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1"
                    && (*date == occurrence_date() || *date == expected_fast_forward_target)
            })
            .times(2)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let repo: Arc<dyn ItemRepo> = Arc::new(MockItemRepo::new());
        let projects: Arc<dyn ProjectRepo> = Arc::new(MockProjectRepo::new());
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        skip_to_next_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            &no_op_item_dependencies(),
            "member1",
            "s1",
            0,
        )
        .await
        .expect("should settle the one real occurrence and fast-forward the cursor");
    }

    #[tokio::test]
    async fn skip_to_next_occurrence_advances_only_once_for_a_completion_basis_series() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        task_series.basis = Some("COMPLETION".to_string());
        task_series.anchor_date = occurrence_date();
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_mark_exdate()
            .withf(|series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && *date == occurrence_date()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        // Exactly one call, to roughly `Utc::now()` — `cursor_value_for_settlement`'s own
        // completion-basis behavior already lands the cursor past "now" in one step, so the
        // fast-forward block is a no-op here (asserted by `times(1)`: a second call with any
        // other date would fail this expectation's count).
        series_mock
            .expect_advance_cursor()
            .withf(|series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && (Utc::now() - *date).num_seconds().abs() < 30
            })
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let repo: Arc<dyn ItemRepo> = Arc::new(MockItemRepo::new());
        let projects: Arc<dyn ProjectRepo> = Arc::new(MockProjectRepo::new());
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        skip_to_next_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            &no_op_item_dependencies(),
            "member1",
            "s1",
            0,
        )
        .await
        .expect("should settle the occurrence without a separate fast-forward call");
    }

    /// Regression test: `delete_series` orphans an already-materialized item (drops the
    /// series row and its own `item_occurrences` rows, but never touches `items` — see
    /// CLAUDE.md's Item series section), so a historical completed item's `series_id` can
    /// point at a series that no longer exists. `skip_to_next_url_for_item` used to call
    /// `get_series` unconditionally and let its `NotFound` propagate, which 404'd the entire
    /// Tasks list for any project with even one such item — exactly what a real, long-lived
    /// project accumulates over time (discovered via prod data copied locally).
    #[tokio::test]
    async fn skip_to_next_url_for_item_is_none_for_an_item_whose_series_was_deleted() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| Ok(None));
        series_mock.expect_get_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut item = Item::new_project_item("p1", "🐕💩 Pickup");
        item.item_type = ItemType::Task(TaskItem {
            series_id: Some("deleted-series".to_string()),
            complete: true,
            ..Default::default()
        });

        let url = skip_to_next_url_for_item(&series_repo, &item, "p1", 0)
            .await
            .expect("should not propagate the deleted series as an error");
        assert_eq!(url, None);
    }

    #[tokio::test]
    async fn skip_or_delete_series_occurrence_deletes_materialized_item_before_marking_exdate() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_get_occurrence().returning(|_, date| {
            Ok(Some(ItemOccurrence {
                series_id: "s1".to_string(),
                occurrence_date: date,
                item_id: Some("materialized-item".to_string()),
                is_exdate: false,
            }))
        });
        series_mock
            .expect_mark_exdate()
            .times(1)
            .returning(|_, _| Ok(()));
        // Event-typed series (default from `series()`) — no cursor to advance.
        series_mock.expect_advance_cursor().times(0);
        // `unlink_deleted_item_occurrence`, called from inside `delete_project_item`.
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|item_id| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some(item_id.to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_delete_occurrence()
            .times(1)
            .returning(|_, _| Ok(()));
        // `unlink_deleted_child_occurrence`, the sibling hook on the same delete path — the
        // deleted item is an occurrence, not a sub-item, so this finds nothing.
        series_mock
            .expect_find_child_occurrence_by_item_id()
            .returning(|_| Ok(None));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let mut items_mock = MockItemRepo::new();
        items_mock
            .expect_get_by_project()
            .returning(|_, _| Ok(Item::new_user_item("owner1", "Standup")));
        items_mock.expect_list_children().returning(|_| Ok(vec![]));
        items_mock
            .expect_list_by_source_event()
            .returning(|_| Ok(vec![]));
        items_mock.expect_delete().times(1).returning(|_| Ok(()));
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);

        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        skip_or_delete_series_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            &no_op_item_dependencies(),
            "owner1",
            "s1",
            occurrence_date(),
            0,
        )
        .await
        .expect("should delete the materialized item, then mark exdate");
    }

    #[tokio::test]
    async fn skip_or_delete_series_occurrence_skips_delete_when_still_virtual() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_mark_exdate()
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        // No expectations set on these mocks at all — mockall panics on any unmocked
        // call, so this asserts `delete_project_item`'s machinery is never reached when
        // the occurrence has no materialized item behind it.
        let projects: Arc<dyn ProjectRepo> = Arc::new(MockProjectRepo::new());
        let repo: Arc<dyn ItemRepo> = Arc::new(MockItemRepo::new());
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        skip_or_delete_series_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            &no_op_item_dependencies(),
            "owner1",
            "s1",
            occurrence_date(),
            0,
        )
        .await
        .expect("should mark exdate without touching the delete path");
    }

    #[tokio::test]
    async fn unskip_occurrence_rejects_when_not_marked_exdate() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock.expect_delete_occurrence().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let result = unskip_occurrence(&series_repo, "s1", occurrence_date(), 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn unskip_occurrence_is_unconditional_for_an_event_typed_series() {
        // `series("p1")` defaults to ItemKind::Event — no cursor concept.
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_get_occurrence().returning(|_, date| {
            Ok(Some(ItemOccurrence {
                series_id: "s1".to_string(),
                occurrence_date: date,
                item_id: None,
                is_exdate: true,
            }))
        });
        series_mock.expect_retreat_cursor().times(0);
        series_mock.expect_clear_cursor().times(0);
        series_mock
            .expect_delete_occurrence()
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        unskip_occurrence(&series_repo, "s1", occurrence_date(), 0)
            .await
            .expect("should unskip unconditionally for an Event-typed series");
    }

    #[tokio::test]
    async fn unskip_occurrence_rejects_out_of_order_for_a_task_series() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        // cursor_date left at None (nothing settled yet) — occurrence_date() can never
        // equal it, so this is out of order regardless of what settled it.
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock.expect_get_occurrence().returning(|_, date| {
            Ok(Some(ItemOccurrence {
                series_id: "s1".to_string(),
                occurrence_date: date,
                item_id: None,
                is_exdate: true,
            }))
        });
        series_mock.expect_delete_occurrence().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let result = unskip_occurrence(&series_repo, "s1", occurrence_date(), 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn unskip_occurrence_retreats_cursor_for_a_non_anchor_task_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        task_series.cursor_date = Some(occurrence_date());
        // anchor_date differs from occurrence_date(), so this isn't the anchor case.
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock.expect_get_occurrence().returning(|_, date| {
            Ok(Some(ItemOccurrence {
                series_id: "s1".to_string(),
                occurrence_date: date,
                item_id: None,
                is_exdate: true,
            }))
        });
        let rule = recurrence::parse(&series("p1").recurrence).unwrap();
        let expected_previous = recurrence::retreat_once(&rule, occurrence_date(), 0);
        series_mock
            .expect_retreat_cursor()
            .withf(move |series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && *date == expected_previous
            })
            .times(1)
            .returning(|_, _| Ok(()));
        series_mock.expect_clear_cursor().times(0);
        series_mock
            .expect_delete_occurrence()
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        unskip_occurrence(&series_repo, "s1", occurrence_date(), 0)
            .await
            .expect("should retreat the cursor and delete the exdate row");
    }

    #[tokio::test]
    async fn unskip_occurrence_clears_cursor_when_unskipping_the_anchor_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        task_series.anchor_date = occurrence_date();
        task_series.cursor_date = Some(occurrence_date());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock.expect_get_occurrence().returning(|_, date| {
            Ok(Some(ItemOccurrence {
                series_id: "s1".to_string(),
                occurrence_date: date,
                item_id: None,
                is_exdate: true,
            }))
        });
        series_mock
            .expect_clear_cursor()
            .withf(|series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && *date == occurrence_date()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        series_mock.expect_retreat_cursor().times(0);
        series_mock
            .expect_delete_occurrence()
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        unskip_occurrence(&series_repo, "s1", occurrence_date(), 0)
            .await
            .expect("should clear the cursor and delete the exdate row");
    }

    #[tokio::test]
    async fn validate_completable_rejects_a_non_current_task_series_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    // Not the series' anchor/current date.
                    occurrence_date: occurrence_date(),
                    item_id: Some("completed-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        // No exdate row at the (actual) current date to self-heal past (2026-08-16 fix).
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let result = validate_completable(&series_repo, "completed-item", 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    /// 2026-08-16 fix: a "current" that's already marked exdate (out-of-band — e.g. a
    /// non-current materialized occurrence deleted before the cursor ever reached it)
    /// must not permanently wedge the series there. `require_current_occurrence` should
    /// walk forward past it, persisting the correction, and treat the next (non-exdate)
    /// date as current.
    #[tokio::test]
    async fn validate_completable_self_heals_past_an_exdate_current_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        // "every 7 days" (series()'s recurrence) — anchor is exdate, one step later
        // (occurrence_date()) is the real, unsettled, completable occurrence.
        let stuck_anchor = occurrence_date() - chrono::Duration::days(7);
        task_series.anchor_date = stuck_anchor;
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("completed-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock
            .expect_get_occurrence()
            .returning(move |_, date| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: date,
                    item_id: None,
                    is_exdate: date == stuck_anchor,
                }))
            });
        series_mock
            .expect_list_series_children()
            .returning(|_| Ok(vec![]));
        series_mock
            .expect_advance_cursor()
            .withf(move |series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && *date == stuck_anchor
            })
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        validate_completable(&series_repo, "completed-item", 0)
            .await
            .expect("should self-heal past the exdate anchor and allow the next occurrence");
    }

    #[tokio::test]
    async fn validate_completable_allows_the_current_task_series_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        // A fresh series' current occurrence is its own anchor_date.
        task_series.anchor_date = occurrence_date();
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("completed-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        // No exdate row at the current date to self-heal past (2026-08-16 fix).
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_list_series_children()
            .returning(|_| Ok(vec![]));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        validate_completable(&series_repo, "completed-item", 0)
            .await
            .expect("the series' own current occurrence should be completable");
    }

    #[tokio::test]
    async fn validate_completable_allows_any_date_for_an_event_series() {
        // series("p1") defaults to ItemKind::Event — no cursor/current concept, so
        // any occurrence date is fine.
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("some-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_list_series_children()
            .returning(|_| Ok(vec![]));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        validate_completable(&series_repo, "some-item", 0)
            .await
            .expect("an Event-typed series has no current-occurrence restriction");
    }

    #[tokio::test]
    async fn validate_completable_is_a_no_op_for_a_non_series_item() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| Ok(None));
        series_mock.expect_get_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        validate_completable(&series_repo, "some-task", 0)
            .await
            .expect("should no-op for an item with no linked occurrence");
    }

    #[tokio::test]
    async fn validate_uncompletable_allows_the_most_recently_completed_task_series_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        task_series.cursor_date = Some(occurrence_date());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("completed-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock.expect_get_occurrence().returning(|_, date| {
            Ok(Some(ItemOccurrence {
                series_id: "s1".to_string(),
                occurrence_date: date,
                item_id: Some("completed-item".to_string()),
                is_exdate: false,
            }))
        });
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        validate_uncompletable(&series_repo, "completed-item")
            .await
            .expect("the series' own most recently completed occurrence should be uncompletable");
    }

    #[tokio::test]
    async fn validate_uncompletable_rejects_an_occurrence_earlier_than_the_cursor() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        // The cursor has already moved past occurrence_date() — some later occurrence
        // was completed/skipped after it.
        let cursor = occurrence_date() + chrono::Duration::days(7);
        task_series.cursor_date = Some(cursor);
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("completed-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock
            .expect_get_occurrence()
            .returning(move |_, date| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: date,
                    item_id: Some("later-item".to_string()),
                    is_exdate: false,
                }))
            });
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let result = validate_uncompletable(&series_repo, "completed-item").await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn validate_uncompletable_rejects_when_the_cursor_occurrence_was_skipped_not_completed() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        task_series.cursor_date = Some(occurrence_date());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    // An earlier occurrence than the (skipped) cursor.
                    occurrence_date: occurrence_date() - chrono::Duration::days(7),
                    item_id: Some("completed-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock.expect_get_occurrence().returning(|_, date| {
            Ok(Some(ItemOccurrence {
                series_id: "s1".to_string(),
                occurrence_date: date,
                item_id: None,
                is_exdate: true,
            }))
        });
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let result = validate_uncompletable(&series_repo, "completed-item").await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn validate_uncompletable_rejects_when_series_has_no_settled_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        task_series.cursor_date = None;
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("completed-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock.expect_get_occurrence().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let result = validate_uncompletable(&series_repo, "completed-item").await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn validate_uncompletable_allows_any_date_for_an_event_series() {
        // series("p1") defaults to ItemKind::Event — no cursor/current concept, so
        // any occurrence date is fine.
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("some-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        validate_uncompletable(&series_repo, "some-item")
            .await
            .expect("an Event-typed series has no cursor-occurrence restriction");
    }

    #[tokio::test]
    async fn validate_uncompletable_is_a_no_op_for_a_non_series_item() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| Ok(None));
        series_mock.expect_get_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        validate_uncompletable(&series_repo, "some-task")
            .await
            .expect("should no-op for an item with no linked occurrence");
    }

    #[tokio::test]
    async fn unlink_deleted_item_occurrence_un_materializes_when_item_came_from_a_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|item_id| {
                assert_eq!(item_id, "deleted-item");
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("deleted-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_delete_occurrence()
            .withf(|series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && *date == occurrence_date()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        series_mock.expect_mark_exdate().times(0);
        series_mock.expect_get_series().times(0);
        series_mock.expect_advance_cursor().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        unlink_deleted_item_occurrence(&series_repo, "deleted-item")
            .await
            .expect("should un-materialize the occurrence");
    }

    #[tokio::test]
    async fn unlink_deleted_item_occurrence_is_a_no_op_for_a_non_series_item() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| Ok(None));
        series_mock.expect_delete_occurrence().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        unlink_deleted_item_occurrence(&series_repo, "some-task")
            .await
            .expect("should no-op for an item with no linked occurrence");
    }

    /// 2026-08-16, second pass: deleting the item behind a Task series' *current*
    /// occurrence must leave `cursor_date` untouched — un-materializing needs no
    /// cursor special-case at all, since `current_occurrence_date` is derived purely
    /// from `cursor_date`/`anchor_date`, never from `item_occurrences` rows. The same
    /// date simply stays current, now itemless and re-materializable rather than
    /// stuck (see `unlink_deleted_item_occurrence`'s doc comment for the real bug this
    /// fixes, and why an earlier delete-time cursor-advance was removed as
    /// unnecessary once un-materializing replaced marking exdate).
    #[tokio::test]
    async fn unlink_deleted_item_occurrence_never_touches_the_cursor_even_for_the_current_task_occurrence()
     {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        let current_date = task_series.anchor_date;
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(move |item_id| {
                assert_eq!(item_id, "deleted-item");
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: current_date,
                    item_id: Some("deleted-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_delete_occurrence()
            .times(1)
            .returning(|_, _| Ok(()));
        series_mock.expect_get_series().times(0);
        series_mock.expect_advance_cursor().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        unlink_deleted_item_occurrence(&series_repo, "deleted-item")
            .await
            .expect("should un-materialize without touching the cursor");
    }

    #[tokio::test]
    async fn record_task_completion_advances_cursor_for_a_materialized_task_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|item_id| {
                assert_eq!(item_id, "completed-item");
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("completed-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock
            .expect_advance_cursor()
            .withf(|series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && *date == occurrence_date()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        record_task_completion(&series_repo, "completed-item")
            .await
            .expect("should advance the cursor");
    }

    #[tokio::test]
    async fn record_task_completion_advances_cursor_to_now_for_a_completion_basis_series() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        task_series.basis = Some("COMPLETION".to_string());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("completed-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock
            .expect_advance_cursor()
            .withf(|series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && (Utc::now() - *date).num_seconds().abs() < 30
            })
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        record_task_completion(&series_repo, "completed-item")
            .await
            .expect("should advance the cursor to roughly now");
    }

    #[tokio::test]
    async fn record_task_completion_is_a_no_op_for_a_non_series_item() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| Ok(None));
        series_mock.expect_get_series().times(0);
        series_mock.expect_advance_cursor().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        record_task_completion(&series_repo, "some-task")
            .await
            .expect("should no-op for an item with no linked occurrence");
    }

    #[tokio::test]
    async fn record_task_completion_does_not_advance_cursor_for_an_event_typed_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("some-event".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_advance_cursor().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        record_task_completion(&series_repo, "some-event")
            .await
            .expect("should no-op for an Event-typed series");
    }

    #[tokio::test]
    async fn record_task_uncompletion_retreats_cursor_to_the_previous_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        // occurrence_date() != task_series.anchor_date, so this isn't the
        // uncomplete-the-anchor case.
        let rule = recurrence::parse(&task_series.recurrence).unwrap();
        let expected_previous = recurrence::retreat_once(&rule, occurrence_date(), 0);
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|item_id| {
                assert_eq!(item_id, "uncompleted-item");
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("uncompleted-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock
            .expect_retreat_cursor()
            .withf(move |series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && *date == expected_previous
            })
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        record_task_uncompletion(&series_repo, "uncompleted-item", 0)
            .await
            .expect("should retreat the cursor to the previous occurrence");
    }

    #[tokio::test]
    async fn record_task_uncompletion_clears_cursor_when_uncompleting_the_anchor_occurrence() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        task_series.anchor_date = occurrence_date();
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("uncompleted-item".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock
            .expect_clear_cursor()
            .withf(|series_id: &str, date: &DateTime<Utc>| {
                series_id == "s1" && *date == occurrence_date()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        record_task_uncompletion(&series_repo, "uncompleted-item", 0)
            .await
            .expect("should clear the cursor back to None");
    }

    #[tokio::test]
    async fn record_task_uncompletion_is_a_no_op_for_a_non_series_item() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| Ok(None));
        series_mock.expect_get_series().times(0);
        series_mock.expect_retreat_cursor().times(0);
        series_mock.expect_clear_cursor().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        record_task_uncompletion(&series_repo, "some-task", 0)
            .await
            .expect("should no-op for an item with no linked occurrence");
    }

    #[tokio::test]
    async fn record_task_uncompletion_does_not_touch_cursor_for_an_event_typed_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_occurrence_by_item_id()
            .returning(|_| {
                Ok(Some(ItemOccurrence {
                    series_id: "s1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: Some("some-event".to_string()),
                    is_exdate: false,
                }))
            });
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_retreat_cursor().times(0);
        series_mock.expect_clear_cursor().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        record_task_uncompletion(&series_repo, "some-event", 0)
            .await
            .expect("should no-op for an Event-typed series");
    }

    #[test]
    fn current_occurrence_date_starts_at_anchor_when_cursor_is_unset() {
        let s = series("p1");
        let rule = recurrence::parse(&s.recurrence).unwrap();

        let current = current_occurrence_date(&s, &rule, 0);

        assert_eq!(current, s.anchor_date);
    }

    #[test]
    fn current_occurrence_date_advances_one_step_past_the_cursor() {
        let mut s = series("p1");
        s.recurrence = "every 3 days".to_string();
        s.cursor_date = Some(s.anchor_date);
        let rule = recurrence::parse(&s.recurrence).unwrap();

        let current = current_occurrence_date(&s, &rule, 0);

        assert_eq!(current, s.anchor_date + chrono::Duration::days(3));
    }

    #[tokio::test]
    async fn skip_occurrence_propagates_not_found_without_marking() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Err(RepoError::NotFound));
        series_mock.expect_mark_exdate().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let result = skip_occurrence(&series_repo, "bogus", occurrence_date(), 0).await;
        assert!(matches!(result, Err(ItemError::NotFound)));
    }

    fn create_params(project_id: &str) -> CreateItemSeriesParams {
        CreateItemSeriesParams {
            project_id: project_id.to_string(),
            name: "Standup".to_string(),
            description: None,
            event_type: None,
            recurrence: "every monday".to_string(),
            anchor_date: occurrence_date(),
            item_type: ItemKind::Event,
            basis: None,
            assigned_to_user_id: None,
            rotation_user_ids: None,
            points: None,
            priority: None,
        }
    }

    fn update_params() -> UpdateItemSeriesParams {
        UpdateItemSeriesParams {
            name: "Retro".to_string(),
            description: Some("Weekly retro".to_string()),
            // event_type is currently unsupported on any series (see
            // validate_series_event_type) — this baseline stays valid by default; tests
            // exercising the rejection set it explicitly.
            event_type: None,
            recurrence: "every friday".to_string(),
            anchor_date: occurrence_date(),
            item_type: ItemKind::Event,
            basis: None,
            assigned_to_user_id: None,
            rotation_user_ids: None,
            points: None,
            priority: None,
        }
    }

    #[tokio::test]
    async fn create_series_creates_after_confirming_membership() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_create_series()
            .withf(|s: &ItemSeries| s.project_id == "p1" && s.name == "Standup")
            .times(1)
            .returning(|_| Ok("new-series-id".to_string()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let id = create_series(
            &projects,
            &teams,
            &series_repo,
            "owner1",
            create_params("p1"),
            0,
        )
        .await
        .expect("owner should be able to create a series");
        assert_eq!(id, "new-series-id");
    }

    #[tokio::test]
    async fn create_series_snaps_an_off_pattern_anchor_onto_the_schedule() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        // Dec 20 2026 is past December's 2nd Sunday (the 13th), so the first occurrence on
        // or after it is Jan 10 2027 — same time of day, recurrence stored canonical.
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_create_series()
            .withf(|s: &ItemSeries| {
                s.anchor_date == utc("2027-01-10T23:59:59Z")
                    && s.recurrence == "every month on the 2nd sunday"
            })
            .times(1)
            .returning(|_| Ok("new-series-id".to_string()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        create_series(
            &projects,
            &teams,
            &series_repo,
            "owner1",
            CreateItemSeriesParams {
                recurrence: "Monthly on the second Sunday".to_string(),
                anchor_date: utc("2026-12-20T23:59:59Z"),
                item_type: ItemKind::Task,
                ..create_params("p1")
            },
            0,
        )
        .await
        .expect("create should succeed");
    }

    #[tokio::test]
    async fn update_series_snaps_an_off_pattern_anchor_onto_the_schedule() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        // Last Friday of December 2026 is the 25th.
        series_mock
            .expect_update_series()
            .withf(|_, s: &ItemSeries| s.anchor_date == utc("2026-12-25T09:00:00Z"))
            .times(1)
            .returning(|_, _| Ok(()));
        series_mock
            .expect_set_rotation_members()
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        update_series(
            &projects,
            &teams,
            &series_repo,
            "owner1",
            "s1",
            UpdateItemSeriesParams {
                recurrence: "last friday of the month".to_string(),
                anchor_date: utc("2026-12-01T09:00:00Z"),
                ..update_params()
            },
            0,
        )
        .await
        .expect("update should succeed");
    }

    #[test]
    fn preview_schedule_reports_the_snapped_anchor_and_upcoming_dates() {
        let p = preview_schedule(
            "Monthly on the second Sunday",
            utc("2026-12-20T23:59:59Z"),
            utc("2026-12-13T12:00:00Z"),
            3,
            0,
        )
        .unwrap();
        assert_eq!(p.recurrence, "every month on the 2nd sunday");
        assert_eq!(p.anchor_date, utc("2027-01-10T23:59:59Z"));
        assert!(p.anchor_moved);
        assert!(!p.has_time_override);
        assert_eq!(
            p.upcoming,
            vec![
                utc("2027-01-10T23:59:59Z"),
                utc("2027-02-14T23:59:59Z"),
                utc("2027-03-14T23:59:59Z"),
            ]
        );
    }

    #[test]
    fn preview_schedule_lists_from_now_for_a_past_anchor() {
        let p = preview_schedule(
            "every monday at 9am",
            utc("2026-01-05T09:00:00Z"),
            utc("2026-12-13T12:00:00Z"),
            2,
            0,
        )
        .unwrap();
        assert!(!p.anchor_moved);
        assert!(p.has_time_override);
        assert_eq!(
            p.upcoming,
            vec![utc("2026-12-14T09:00:00Z"), utc("2026-12-21T09:00:00Z")]
        );
    }

    #[test]
    fn preview_schedule_returns_the_parse_error() {
        let err = preview_schedule(
            "every purple",
            utc("2026-12-20T00:00:00Z"),
            utc("2026-12-13T00:00:00Z"),
            3,
            0,
        )
        .unwrap_err();
        assert!(matches!(err, ItemError::Invalid(m) if m.contains("unrecognized recurrence")));
    }

    #[tokio::test]
    async fn create_series_rejects_non_member() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(MockItemSeriesRepo::new());

        let result = create_series(
            &projects,
            &teams,
            &series_repo,
            "not-the-owner",
            create_params("p1"),
            0,
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn create_series_creates_a_task_typed_series() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_create_series()
            .withf(|s: &ItemSeries| s.item_type == ItemKind::Task)
            .times(1)
            .returning(|_| Ok("new-series-id".to_string()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        let id = create_series(&projects, &teams, &series_repo, "owner1", params, 0)
            .await
            .expect("owner should be able to create a task-typed series");
        assert_eq!(id, "new-series-id");
    }

    #[tokio::test]
    async fn create_series_rejects_assignment_on_event_series() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(shared_project()));
        projects_mock
            .expect_member_role()
            .returning(|_, _| Ok(Some(crate::domain::team::TeamRole::Member)));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Event;
        params.assigned_to_user_id = Some("member1".to_string());
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_rejects_points_on_a_personal_project() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.points = Some(10);
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_honors_assignment_and_points_for_a_team_project_admin() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(shared_project()));
        projects_mock
            .expect_member_role()
            .returning(|_, _| Ok(Some(crate::domain::team::TeamRole::Admin)));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_create_series()
            .withf(|s: &ItemSeries| {
                s.assigned_to_user_id == Some("member1".to_string()) && s.points == Some(10)
            })
            .times(1)
            .returning(|_| Ok("new-series-id".to_string()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.assigned_to_user_id = Some("member1".to_string());
        params.points = Some(10);
        let id = create_series(&projects, &teams, &series_repo, "admin1", params, 0)
            .await
            .expect("admin should be able to set assignment and points");
        assert_eq!(id, "new-series-id");
    }

    #[tokio::test]
    async fn create_series_drops_points_but_keeps_assignment_for_a_non_admin() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(shared_project()));
        projects_mock
            .expect_member_role()
            .returning(|_, _| Ok(Some(crate::domain::team::TeamRole::Member)));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_create_series()
            .withf(|s: &ItemSeries| {
                s.assigned_to_user_id == Some("member1".to_string()) && s.points.is_none()
            })
            .times(1)
            .returning(|_| Ok("new-series-id".to_string()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.assigned_to_user_id = Some("member1".to_string());
        params.points = Some(10);
        let id = create_series(&projects, &teams, &series_repo, "member1", params, 0)
            .await
            .expect("non-admin member should still be able to set assignment");
        assert_eq!(id, "new-series-id");
    }

    #[tokio::test]
    async fn create_series_rejects_both_fixed_assignee_and_rotation() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(shared_project()));
        projects_mock
            .expect_member_role()
            .returning(|_, _| Ok(Some(crate::domain::team::TeamRole::Member)));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.assigned_to_user_id = Some("member1".to_string());
        params.rotation_user_ids = Some(vec!["member1".to_string(), "member2".to_string()]);
        let result = create_series(&projects, &teams, &series_repo, "member1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_rejects_an_explicitly_empty_rotation_list() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(shared_project()));
        projects_mock
            .expect_member_role()
            .returning(|_, _| Ok(Some(crate::domain::team::TeamRole::Member)));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.rotation_user_ids = Some(vec![]);
        let result = create_series(&projects, &teams, &series_repo, "member1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_rejects_a_rotation_member_who_is_not_a_project_member() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(shared_project()));
        projects_mock.expect_member_role().returning(|_, user_id| {
            if user_id == "member1" {
                Ok(Some(crate::domain::team::TeamRole::Member))
            } else {
                Ok(None)
            }
        });
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.rotation_user_ids = Some(vec!["member1".to_string(), "stranger".to_string()]);
        let result = create_series(&projects, &teams, &series_repo, "member1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_sets_rotation_members_and_clears_fixed_assignee() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(shared_project()));
        projects_mock
            .expect_member_role()
            .returning(|_, _| Ok(Some(crate::domain::team::TeamRole::Member)));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_create_series()
            .withf(|s: &ItemSeries| s.assigned_to_user_id.is_none())
            .times(1)
            .returning(|_| Ok("new-series-id".to_string()));
        series_mock
            .expect_set_rotation_members()
            .withf(|series_id: &str, ids: &[String]| {
                series_id == "new-series-id"
                    && ids == ["member1".to_string(), "member2".to_string()]
            })
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.rotation_user_ids = Some(vec!["member1".to_string(), "member2".to_string()]);
        let id = create_series(&projects, &teams, &series_repo, "member1", params, 0)
            .await
            .expect("member should be able to set up a rotation");
        assert_eq!(id, "new-series-id");
    }

    #[tokio::test]
    async fn create_series_rejects_template_item_type() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Template;
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_rejects_simple_item_type() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Simple;
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_rejects_event_type_on_task_series() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.event_type = Some("rain".to_string());
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_rejects_event_type_on_event_series() {
        // event_type is currently unsupported on any series, not just Task — see
        // validate_series_event_type's doc comment for why. This was previously allowed.
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Event;
        params.event_type = Some("rain".to_string());
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_allows_task_series_without_event_type() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_create_series()
            .times(1)
            .returning(|_| Ok("new-series-id".to_string()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.event_type = None;
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn create_series_rejects_completion_basis_on_event_series() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Event;
        params.basis = Some("COMPLETION".to_string());
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_rejects_due_date_basis_since_it_was_retired() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        // "DUE_DATE" used to be a legal opt-in on a TASK series (materializing onto
        // due_date instead of scheduled_date) — retired 2026-09-05 since a Task series
        // now always materializes onto due_date. It's rejected the same way any other
        // unrecognized string is, not silently treated as the (now identical) default.
        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.event_type = None;
        params.basis = Some("DUE_DATE".to_string());
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_rejects_an_unrecognized_basis_value() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.event_type = None;
        params.basis = Some("BOGUS".to_string());
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_rejects_completion_basis_on_an_ineligible_pattern() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_create_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.event_type = None;
        // create_params()'s default recurrence is "every monday" — a WeeklyDay pattern,
        // not an "every N units" one.
        params.basis = Some("COMPLETION".to_string());
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn create_series_allows_completion_basis_on_an_eligible_task_series() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_create_series()
            .withf(|s: &ItemSeries| s.basis.as_deref() == Some("COMPLETION"))
            .times(1)
            .returning(|_| Ok("new-series-id".to_string()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut params = create_params("p1");
        params.item_type = ItemKind::Task;
        params.event_type = None;
        params.recurrence = "every 3 days".to_string();
        params.basis = Some("COMPLETION".to_string());
        let result = create_series(&projects, &teams, &series_repo, "owner1", params, 0).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn update_series_rejects_event_type_on_task_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        // A Task-typed stored series, so `params.item_type = Task` below isn't also a kind
        // change — that's rejected on its own now, which would mask the event_type rejection
        // this test is actually about.
        series_mock
            .expect_get_series()
            .returning(|_| Ok(task_series()));
        series_mock.expect_update_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let mut params = update_params();
        params.item_type = ItemKind::Task;
        params.event_type = Some("meeting".to_string());
        let result =
            update_series(&projects, &teams, &series_repo, "owner1", "s1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn update_series_rejects_event_type_on_event_series() {
        // event_type is currently unsupported on any series, not just Task — this
        // combination was previously allowed.
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_update_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let mut params = update_params();
        params.item_type = ItemKind::Event;
        params.event_type = Some("meeting".to_string());
        let result =
            update_series(&projects, &teams, &series_repo, "owner1", "s1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn update_series_rejects_template_item_type() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_update_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let mut params = update_params();
        params.item_type = ItemKind::Template;
        let result =
            update_series(&projects, &teams, &series_repo, "owner1", "s1", params, 0).await;
        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    #[tokio::test]
    async fn get_series_returns_series_for_a_member() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = get_series(&projects, &teams, &series_repo, "owner1", "s1")
            .await
            .expect("owner should be able to read the series");
        assert_eq!(result.name, "Standup");
    }

    #[tokio::test]
    async fn get_series_propagates_not_found() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Err(RepoError::NotFound));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let projects: Arc<dyn ProjectRepo> = Arc::new(MockProjectRepo::new());
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = get_series(&projects, &teams, &series_repo, "owner1", "bogus").await;
        assert!(matches!(result, Err(ItemError::NotFound)));
    }

    #[tokio::test]
    async fn delete_series_deletes_after_confirming_membership() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_delete_series()
            .withf(|series_id: &str| series_id == "s1")
            .times(1)
            .returning(|_| Ok(()));
        series_mock
            .expect_delete_series_children_for_series()
            .withf(|series_id: &str| series_id == "s1")
            .times(1)
            .returning(|_| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        delete_series(&projects, &teams, &series_repo, "owner1", "s1")
            .await
            .expect("owner should be able to delete the series");
    }

    #[tokio::test]
    async fn delete_series_rejects_non_member() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_delete_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = delete_series(&projects, &teams, &series_repo, "not-the-owner", "s1").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn delete_series_propagates_not_found() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Err(RepoError::NotFound));
        series_mock.expect_delete_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let projects: Arc<dyn ProjectRepo> = Arc::new(MockProjectRepo::new());
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = delete_series(&projects, &teams, &series_repo, "owner1", "bogus").await;
        assert!(matches!(result, Err(ItemError::NotFound)));
    }

    #[tokio::test]
    async fn update_series_overwrites_fields_after_confirming_membership() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_update_series()
            .withf(|series_id: &str, s: &ItemSeries| {
                series_id == "s1" && s.project_id == "p1" && s.name == "Retro"
            })
            .times(1)
            .returning(|_, _| Ok(()));
        series_mock
            .expect_set_rotation_members()
            .withf(|_, ids: &[String]| ids.is_empty())
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        update_series(
            &projects,
            &teams,
            &series_repo,
            "owner1",
            "s1",
            update_params(),
            0,
        )
        .await
        .expect("owner should be able to update the series");
    }

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    /// Pacific Standard Time under the `getTimezoneOffset` convention.
    const PST: i32 = 480;

    #[test]
    fn realigned_cursor_snaps_an_old_time_of_day_onto_the_new_anchor_time() {
        // The production case: a daily series settled through Nov 21 at its old 7:59 PM,
        // then re-anchored to 3:30 PM. That day's 3:30 PM counts as done, so Nov 22's
        // 3:30 PM — not 7:59 PM — becomes current.
        let rule = recurrence::parse("every day").unwrap();
        let new_anchor = utc("2026-10-01T23:30:00Z"); // Oct 1, 3:30 PM PST
        let cursor = utc("2026-11-22T03:59:00Z"); // Nov 21, 7:59 PM PST

        let realigned = realigned_cursor(&rule, new_anchor, cursor, PST).unwrap();

        assert_eq!(realigned, utc("2026-11-21T23:30:00Z"));
        assert_eq!(
            recurrence::advance_once(&rule, realigned, PST),
            utc("2026-11-22T23:30:00Z")
        );
    }

    #[test]
    fn realigned_cursor_counts_a_later_time_the_same_day_as_already_settled() {
        let rule = recurrence::parse("every day").unwrap();
        let new_anchor = utc("2026-10-02T05:00:00Z"); // Oct 1, 9:00 PM PST
        let cursor = utc("2026-11-22T03:59:00Z"); // Nov 21, 7:59 PM PST

        assert_eq!(
            realigned_cursor(&rule, new_anchor, cursor, PST),
            Some(utc("2026-11-22T05:00:00Z")) // Nov 21, 9:00 PM PST
        );
    }

    #[test]
    fn realigned_cursor_clears_when_the_new_anchor_is_after_the_cursor_day() {
        let rule = recurrence::parse("every day").unwrap();
        let new_anchor = utc("2026-12-01T23:30:00Z");
        let cursor = utc("2026-11-22T03:59:00Z");

        assert_eq!(realigned_cursor(&rule, new_anchor, cursor, PST), None);
    }

    /// A daily Task series settled through Nov 21 at 7:59 PM PST, anchored at that time.
    fn settled_daily_task_series() -> ItemSeries {
        ItemSeries {
            item_type: ItemKind::Task,
            recurrence: "every day".to_string(),
            anchor_date: utc("2026-10-02T03:59:00Z"),
            cursor_date: Some(utc("2026-11-22T03:59:00Z")),
            ..series("p1")
        }
    }

    fn task_update_params(anchor_date: DateTime<Utc>) -> UpdateItemSeriesParams {
        UpdateItemSeriesParams {
            item_type: ItemKind::Task,
            recurrence: "every day".to_string(),
            anchor_date,
            ..update_params()
        }
    }

    async fn run_task_series_update(
        stored: ItemSeries,
        params: UpdateItemSeriesParams,
        expect_replace: Option<Option<DateTime<Utc>>>,
    ) {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(stored.clone()));
        series_mock.expect_update_series().returning(|_, _| Ok(()));
        series_mock
            .expect_set_rotation_members()
            .returning(|_, _| Ok(()));
        match expect_replace {
            Some(expected_new) => {
                series_mock
                    .expect_replace_cursor()
                    .withf(move |id, expected_old, new| {
                        id == "s1"
                            && *expected_old == utc("2026-11-22T03:59:00Z")
                            && *new == expected_new
                    })
                    .times(1)
                    .returning(|_, _, _| Ok(()));
            }
            None => {
                series_mock.expect_replace_cursor().times(0);
            }
        }
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        update_series(&projects, &teams, &series_repo, "owner1", "s1", params, PST)
            .await
            .expect("update should succeed");
    }

    #[tokio::test]
    async fn update_series_realigns_the_cursor_when_the_anchor_moves() {
        run_task_series_update(
            settled_daily_task_series(),
            task_update_params(utc("2026-10-01T23:30:00Z")),
            Some(Some(utc("2026-11-21T23:30:00Z"))),
        )
        .await;
    }

    #[tokio::test]
    async fn update_series_leaves_an_on_schedule_cursor_alone() {
        let stored = settled_daily_task_series();
        let anchor = stored.anchor_date;
        run_task_series_update(stored, task_update_params(anchor), None).await;
    }

    #[tokio::test]
    async fn update_series_heals_a_stranded_cursor_even_when_nothing_changed() {
        // The anchor was already moved to 3:30 PM before re-alignment existed, so the cursor
        // is still at the old 7:59 PM; re-saving the series unchanged puts it back.
        let stored = ItemSeries {
            anchor_date: utc("2026-10-01T23:30:00Z"),
            ..settled_daily_task_series()
        };
        let anchor = stored.anchor_date;
        run_task_series_update(
            stored,
            task_update_params(anchor),
            Some(Some(utc("2026-11-21T23:30:00Z"))),
        )
        .await;
    }

    #[tokio::test]
    async fn update_series_leaves_a_completion_basis_cursor_alone() {
        let stored = ItemSeries {
            basis: Some("COMPLETION".to_string()),
            ..settled_daily_task_series()
        };
        let params = UpdateItemSeriesParams {
            basis: Some("COMPLETION".to_string()),
            ..task_update_params(utc("2026-10-01T23:30:00Z"))
        };
        run_task_series_update(stored, params, None).await;
    }

    #[tokio::test]
    async fn update_series_rejects_changing_the_item_type() {
        let mut series_mock = MockItemSeriesRepo::new();
        // Stored as an Event series...
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_update_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        // ...and asked to become a Task series. Rejected outright: the kind is fixed at
        // creation, so already-materialized occurrences can never disagree with it.
        let mut params = update_params();
        params.item_type = ItemKind::Task;
        let err = update_series(&projects, &teams, &series_repo, "owner1", "s1", params, 0)
            .await
            .expect_err("a series' kind is immutable");
        assert!(matches!(err, ItemError::Invalid(msg) if msg.contains("cannot be changed")));
    }

    #[tokio::test]
    async fn update_series_rejects_non_member() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_update_series().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = update_series(
            &projects,
            &teams,
            &series_repo,
            "not-the-owner",
            "s1",
            update_params(),
            0,
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn list_series_for_project_returns_series_for_a_member() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_list_series_for_project()
            .returning(|_| Ok(vec![series("p1")]));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = list_series_for_project(&projects, &teams, &series_repo, "owner1", "p1")
            .await
            .expect("owner should be able to list series");
        assert_eq!(result.len(), 1);
    }

    #[tokio::test]
    async fn list_series_for_project_rejects_non_member() {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(MockItemSeriesRepo::new());

        let result =
            list_series_for_project(&projects, &teams, &series_repo, "not-the-owner", "p1").await;
        assert!(result.is_err());
    }

    fn series_ex(
        id: &str,
        project_id: &str,
        name: &str,
        recurrence: &str,
        anchor: DateTime<Utc>,
    ) -> ItemSeries {
        ItemSeries {
            id: id.to_string(),
            project_id: project_id.to_string(),
            name: name.to_string(),
            description: None,
            event_type: None,
            recurrence: recurrence.to_string(),
            anchor_date: anchor,
            item_type: ItemKind::Event,
            cursor_date: None,
            basis: None,
            assigned_to_user_id: None,
            points: None,
            priority: None,
        }
    }

    fn anchor() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    #[tokio::test]
    async fn list_occurrence_states_classifies_materialized_skipped_and_virtual_dates() {
        let s = series_ex("s1", "p1", "Standup", "every 7 days", anchor());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_list_series_for_project()
            .returning(move |_| Ok(vec![s.clone()]));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(Vec::new()));
        series_mock
            .expect_list_occurrences_between()
            .returning(|_, _, _| {
                Ok(vec![
                    ItemOccurrence {
                        series_id: "s1".to_string(),
                        occurrence_date: anchor(),
                        item_id: Some("item-a".to_string()),
                        is_exdate: false,
                    },
                    ItemOccurrence {
                        series_id: "s1".to_string(),
                        occurrence_date: anchor() + chrono::Duration::days(7),
                        item_id: None,
                        is_exdate: true,
                    },
                ])
            });
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let users: Arc<dyn UserRepo> = Arc::new(MockUserRepo::new());

        let range_start = anchor() - chrono::Duration::days(1);
        let range_end = anchor() + chrono::Duration::days(20);
        let mut result = list_occurrence_states_for_project(
            &series_repo,
            &users,
            "p1",
            range_start,
            range_end,
            0,
        )
        .await
        .unwrap();
        result.sort_by_key(|o| o.occurrence_date);

        assert_eq!(result.len(), 3);
        assert_eq!(result[0].occurrence_date, anchor());
        assert_eq!(
            result[0].state,
            OccurrenceState::Materialized {
                item_id: "item-a".to_string()
            }
        );
        assert_eq!(
            result[1].occurrence_date,
            anchor() + chrono::Duration::days(7)
        );
        assert_eq!(result[1].state, OccurrenceState::Skipped);
        assert_eq!(
            result[2].occurrence_date,
            anchor() + chrono::Duration::days(14)
        );
        assert_eq!(result[2].state, OccurrenceState::Virtual);
    }

    #[tokio::test]
    async fn list_occurrence_states_marks_the_task_series_current_occurrence() {
        let mut s = series_ex("s1", "p1", "Daily chore", "every 7 days", anchor());
        s.item_type = ItemKind::Task;
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_list_series_for_project()
            .returning(move |_| Ok(vec![s.clone()]));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(Vec::new()));
        series_mock
            .expect_list_occurrences_between()
            .returning(|_, _, _| Ok(vec![]));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let users: Arc<dyn UserRepo> = Arc::new(MockUserRepo::new());

        // A window that doesn't naturally contain the series' current (anchor)
        // occurrence at all — exercises the same "current is force-injected even
        // outside the caller's window" behavior list_virtual_occurrences_for_project_
        // unchecked already relies on (see its own doc comment).
        let range_start = anchor() + chrono::Duration::days(3);
        let range_end = anchor() + chrono::Duration::days(4);
        let result = list_occurrence_states_for_project(
            &series_repo,
            &users,
            "p1",
            range_start,
            range_end,
            0,
        )
        .await
        .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].occurrence_date, anchor());
        assert!(result[0].is_current);
        assert_eq!(result[0].state, OccurrenceState::Virtual);
    }

    #[tokio::test]
    async fn list_occurrence_states_rotates_assignee_by_occurrence_position() {
        let s = series_ex("s1", "p1", "Trash day", "every 7 days", anchor());
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_list_series_for_project()
            .returning(move |_| Ok(vec![s.clone()]));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(vec!["alice".to_string(), "bob".to_string()]));
        series_mock
            .expect_list_occurrences_between()
            .returning(|_, _, _| Ok(vec![]));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut users_mock = MockUserRepo::new();
        users_mock.expect_get().returning(|user_id| {
            let first_name = match user_id {
                "alice" => "Alice",
                "bob" => "Bob",
                other => panic!("unexpected user id {other}"),
            };
            Ok(crate::domain::user::User::new(first_name, "Doe"))
        });
        let users: Arc<dyn UserRepo> = Arc::new(users_mock);

        let range_start = anchor() - chrono::Duration::days(1);
        let range_end = anchor() + chrono::Duration::days(20);
        let mut result = list_occurrence_states_for_project(
            &series_repo,
            &users,
            "p1",
            range_start,
            range_end,
            0,
        )
        .await
        .unwrap();
        result.sort_by_key(|o| o.occurrence_date);

        // Index 0 (anchor), 1 (anchor+7d), 2 (anchor+14d) — alternates alice/bob/alice,
        // matching rotation_assignee's `index % rotation.len()`.
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].assigned_to_user_id.as_deref(), Some("alice"));
        assert_eq!(
            result[0].assigned_to_user_name.as_deref(),
            Some("Alice Doe")
        );
        assert_eq!(result[1].assigned_to_user_id.as_deref(), Some("bob"));
        assert_eq!(result[1].assigned_to_user_name.as_deref(), Some("Bob Doe"));
        assert_eq!(result[2].assigned_to_user_id.as_deref(), Some("alice"));
        assert_eq!(
            result[2].assigned_to_user_name.as_deref(),
            Some("Alice Doe")
        );
    }

    #[tokio::test]
    async fn materializes_a_task_with_the_rotation_members_turn_as_assignee() {
        let mut task_series = series("p1");
        task_series.item_type = ItemKind::Task;
        // Third occurrence (index 2) after the anchor, on a two-person rotation —
        // 2 % 2 == 0, so it's the first member's ("alice") turn again.
        let occurrence = task_series.anchor_date + chrono::Duration::days(14);
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(move |_| Ok(task_series.clone()));
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(vec!["alice".to_string(), "bob".to_string()]));
        series_mock
            .expect_record_materialized_occurrence()
            .times(1)
            .returning(|_, _, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(shared_project()));
        projects_mock
            .expect_member_role()
            .returning(|_, _| Ok(Some(crate::domain::team::TeamRole::Member)));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let mut items_mock = MockItemRepo::new();
        items_mock
            .expect_create()
            .withf(|item: &Item| item.assigned_to_user_id().as_deref() == Some("alice"))
            .times(1)
            .returning(|_| Ok("new-item-id".to_string()));
        items_mock
            .expect_get_by_project()
            .returning(|_, _| Ok(Item::new_project_item("p1", "Trash day")));
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);

        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let item = get_or_materialize_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "s1",
            occurrence,
            0,
        )
        .await
        .expect("should materialize with the rotation's computed assignee");

        assert_eq!(item.name, "Trash day");
    }

    // --- Series sub-items (Stage 2) ---

    fn child(id: &str, name: &str, days_before: i32) -> ItemSeriesChild {
        ItemSeriesChild {
            id: id.to_string(),
            series_id: "s1".to_string(),
            name: name.to_string(),
            description: None,
            days_before,
            priority: Some(2),
            sort_order: 0,
        }
    }

    fn task_series() -> ItemSeries {
        let mut s = series("p1");
        s.item_type = ItemKind::Task;
        s.name = "Party".to_string();
        s
    }

    fn parent_cycle(date: DateTime<Utc>, state: OccurrenceState) -> ProjectOccurrence {
        ProjectOccurrence {
            series_id: "s1".to_string(),
            series_name: "Party".to_string(),
            item_type: ItemKind::Task,
            event_type: None,
            occurrence_date: date,
            is_current: false,
            assigned_to_user_id: None,
            assigned_to_user_name: None,
            state,
            is_due_date_basis: false,
            priority: None,
        }
    }

    #[test]
    fn child_occurrence_date_lands_days_before_the_parent_cycle() {
        let parent = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let date = child_occurrence_date(parent, 30, 0);
        assert_eq!(
            date.date_naive(),
            (parent - chrono::Duration::days(30)).date_naive()
        );
        // End-of-day, like every other offset-derived deadline.
        assert_eq!(date.time().to_string(), "23:59:59");
    }

    #[test]
    fn child_occurrence_date_with_no_lead_time_is_the_parent_cycles_own_day() {
        let parent = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        assert_eq!(
            child_occurrence_date(parent, 0, 0).date_naive(),
            parent.date_naive()
        );
    }

    #[tokio::test]
    async fn fan_out_produces_one_view_per_definition_per_cycle_with_offset_dates() {
        let cycle_one = occurrence_date();
        let cycle_two = occurrence_date() + chrono::Duration::days(7);
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_list_series_children()
            .withf(|series_id: &str| series_id == "s1")
            .times(1)
            .returning(|_| {
                Ok(vec![
                    child("c1", "Book venue", 30),
                    child("c2", "Send invites", 14),
                ])
            });
        // One range query for the whole series, not one per cycle.
        series_mock
            .expect_list_child_occurrences_for_series()
            .times(1)
            .returning(|_, _, _| Ok(vec![]));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let occurrences = vec![
            parent_cycle(cycle_one, OccurrenceState::Virtual),
            parent_cycle(cycle_two, OccurrenceState::Virtual),
        ];
        let views = fan_out_child_occurrences(&series_repo, &occurrences, 0)
            .await
            .expect("fan-out should succeed");

        assert_eq!(views.len(), 4);
        assert!(views.iter().all(|v| v.item_id.is_none()));
        let venue = views
            .iter()
            .find(|v| v.child_id == "c1" && v.parent_occurrence_date == cycle_one)
            .expect("first cycle's venue sub-item");
        assert_eq!(venue.child_name, "Book venue");
        assert_eq!(venue.series_name, "Party");
        assert_eq!(venue.priority, Some(2));
        assert_eq!(
            venue.date.date_naive(),
            (cycle_one - chrono::Duration::days(30)).date_naive()
        );
        let invites = views
            .iter()
            .find(|v| v.child_id == "c2" && v.parent_occurrence_date == cycle_two)
            .expect("second cycle's invites sub-item");
        assert_eq!(
            invites.date.date_naive(),
            (cycle_two - chrono::Duration::days(14)).date_naive()
        );
    }

    #[tokio::test]
    async fn fan_out_marks_a_materialized_cycle_with_its_item_id() {
        let cycle = occurrence_date();
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_list_series_children()
            .returning(|_| Ok(vec![child("c1", "Book venue", 30)]));
        series_mock
            .expect_list_child_occurrences_for_series()
            .returning(move |_, _, _| {
                Ok(vec![SeriesChildOccurrence {
                    child_id: "c1".to_string(),
                    occurrence_date: cycle,
                    item_id: "venue-item".to_string(),
                }])
            });
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let occurrences = vec![parent_cycle(cycle, OccurrenceState::Virtual)];
        let views = fan_out_child_occurrences(&series_repo, &occurrences, 0)
            .await
            .expect("fan-out should succeed");

        assert_eq!(views.len(), 1);
        assert_eq!(views[0].item_id, Some("venue-item".to_string()));
    }

    #[tokio::test]
    async fn fan_out_skips_a_skipped_parent_cycle() {
        let mut series_mock = MockItemSeriesRepo::new();
        // Never even asks for the definitions — a skipped cycle never materializes, so its
        // preparation work is moot.
        series_mock.expect_list_series_children().times(0);
        series_mock
            .expect_list_child_occurrences_for_series()
            .times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let occurrences = vec![parent_cycle(occurrence_date(), OccurrenceState::Skipped)];
        let views = fan_out_child_occurrences(&series_repo, &occurrences, 0)
            .await
            .expect("fan-out should succeed");

        assert!(views.is_empty());
    }

    #[tokio::test]
    async fn fan_out_ignores_event_series_without_querying_them() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_list_series_children().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut event_cycle = parent_cycle(occurrence_date(), OccurrenceState::Virtual);
        event_cycle.item_type = ItemKind::Event;
        let views = fan_out_child_occurrences(&series_repo, &[event_cycle], 0)
            .await
            .expect("fan-out should succeed");

        assert!(views.is_empty());
    }

    #[tokio::test]
    async fn max_child_lead_days_takes_the_largest_across_every_task_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_list_series_for_project().returning(|_| {
            let mut a = task_series();
            a.id = "s1".to_string();
            let mut b = task_series();
            b.id = "s2".to_string();
            Ok(vec![a, b])
        });
        series_mock
            .expect_list_series_children()
            .returning(|series_id: &str| {
                Ok(match series_id {
                    "s1" => vec![child("c1", "Book venue", 30)],
                    _ => vec![child("c2", "Send invites", 90)],
                })
            });
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        // The calendars widen their occurrence query by this much — taking anything less than
        // the true maximum would silently drop exactly the longest lead-time rows.
        assert_eq!(
            max_child_lead_days(&series_repo, "p1")
                .await
                .expect("should succeed"),
            90
        );
    }

    #[tokio::test]
    async fn max_child_lead_days_is_zero_with_no_sub_items_and_skips_event_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        // `series("p1")` is Event-typed, and an Event series can never carry sub-items — so it
        // is skipped without a definition query at all, leaving the lookahead at zero and the
        // calendars' occurrence range exactly what it was before sub-items existed.
        series_mock
            .expect_list_series_for_project()
            .returning(|_| Ok(vec![series("p1")]));
        series_mock.expect_list_series_children().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        assert_eq!(
            max_child_lead_days(&series_repo, "p1")
                .await
                .expect("should succeed"),
            0
        );
    }

    /// Builds a bare `Task` `Item` with the given id and optional parent — enough for
    /// `is_materialized_sub_item`, which only reads `id` and `parent_item_id`.
    fn task_item(id: &str, parent_item_id: Option<&str>) -> Item {
        let mut item = Item::new_task("u1", "Book venue");
        item.id = id.to_string();
        item.item_type = crate::domain::item::ItemType::Task(crate::domain::item::TaskItem {
            parent_item_id: parent_item_id.map(str::to_string),
            ..Default::default()
        });
        item
    }

    #[tokio::test]
    async fn is_materialized_sub_item_is_true_when_a_child_occurrence_row_points_at_the_item() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_child_occurrence_by_item_id()
            .withf(|item_id: &str| item_id == "child-item-id")
            .times(1)
            .returning(|_| {
                Ok(Some(SeriesChildOccurrence {
                    child_id: "c1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: "child-item-id".to_string(),
                }))
            });
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        assert!(
            is_materialized_sub_item(&series_repo, &task_item("child-item-id", Some("parent")))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn is_materialized_sub_item_is_false_for_an_ordinary_hand_added_child() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_child_occurrence_by_item_id()
            .times(1)
            .returning(|_| Ok(None));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        assert!(
            !is_materialized_sub_item(&series_repo, &task_item("some-item", Some("parent")))
                .await
                .unwrap()
        );
    }

    /// A series occurrence is always top-level, so the top-level half of `Row::materialized_occurrence`
    /// (`skip_url_for_item`) already covers it — this helper must not spend a query re-asking.
    #[tokio::test]
    async fn is_materialized_sub_item_skips_the_query_entirely_for_a_top_level_item() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_child_occurrence_by_item_id()
            .never();
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        assert!(
            !is_materialized_sub_item(&series_repo, &task_item("top-level-item", None))
                .await
                .unwrap()
        );
    }

    #[test]
    fn sub_item_occurrence_urls_address_the_definition_and_the_parent_cycle_only() {
        let view = SeriesChildOccurrenceView {
            child_id: "c1".to_string(),
            child_name: "Book venue".to_string(),
            description: None,
            series_id: "s1".to_string(),
            series_name: "Party".to_string(),
            parent_occurrence_date: occurrence_date(),
            date: occurrence_date(),
            days_before: 0,
            priority: None,
            sort_order: 0,
            item_id: None,
        };
        let ts = occurrence_date().timestamp();
        assert_eq!(
            view.detail_url("p1"),
            format!("/web/projects/p1/series/s1/occurrences/{ts}/children/c1")
        );
        // The edit form hangs off the same address — nothing in either URL names an item,
        // which is what lets both render (and only the PUT materialize).
        assert_eq!(
            view.edit_url("p1"),
            format!("/web/projects/p1/series/s1/occurrences/{ts}/children/c1/edit")
        );
    }

    #[tokio::test]
    async fn materializing_a_sub_item_materializes_its_parent_and_nests_under_it() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series_child()
            .withf(|child_id: &str| child_id == "c1")
            .returning(|_| Ok(child("c1", "Book venue", 30)));
        series_mock
            .expect_get_series()
            .returning(|_| Ok(task_series()));
        series_mock
            .expect_get_child_occurrence()
            .returning(|_, _| Ok(None));
        // The parent occurrence is still virtual and gets materialized first.
        series_mock
            .expect_get_occurrence()
            .returning(|_, _| Ok(None));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(Vec::new()));
        series_mock
            .expect_record_materialized_occurrence()
            .withf(|series_id: &str, _date, item_id: &str| {
                series_id == "s1" && item_id == "parent-item-id"
            })
            .times(1)
            .returning(|_, _, _| Ok(()));
        series_mock
            .expect_record_materialized_child_occurrence()
            .withf(|child_id: &str, date: &DateTime<Utc>, item_id: &str| {
                child_id == "c1" && *date == occurrence_date() && item_id == "child-item-id"
            })
            .times(1)
            .returning(|_, _, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        projects_mock
            .expect_find_personal_project()
            .returning(|_| Ok(None));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let mut items_mock = MockItemRepo::new();
        items_mock
            .expect_create()
            .withf(|item: &Item| item.parent_item_id().is_none())
            .times(1)
            .returning(|_| Ok("parent-item-id".to_string()));
        items_mock
            .expect_create()
            .withf(|item: &Item| {
                item.parent_item_id() == Some("parent-item-id".to_string())
                    && item.kind() == ItemKind::Task
                    && item.name == "Book venue"
                    // Negated at the boundary, so `Item::validate`'s "cannot be positive"
                    // rule holds by construction.
                    && item.due_offset_days() == Some(-30)
                    && item.priority() == Some(2)
                    && !item.has_due_time()
                    // A Task series always materializes its parent occurrence onto due_date
                    // (the retired scheduled-date basis used to leave this undated — see
                    // ItemSeries::basis's doc comment — but that's no longer reachable), so
                    // `create_item`'s offset recompute has a real anchor and the sub-item
                    // lands on its true lead-time date.
                    && item.due_date().map(|d| d.date_naive())
                        == Some((occurrence_date() - chrono::Duration::days(30)).date_naive())
                    // A sub-item is a child *of* an occurrence, not an occurrence itself.
                    && item.series_id().is_none()
            })
            .times(1)
            .returning(|_| Ok("child-item-id".to_string()));
        // `create_item` resolves the new child's offset anchor by walking up to its top-level
        // ancestor — the freshly materialized parent occurrence, which (being Task-typed)
        // carries a due_date. Registered before (mockall tries expectations in registration
        // order) and scoped to `"parent-item-id"` specifically, so the generic `get_by_project`
        // stub below still answers every other lookup.
        items_mock
            .expect_get_by_project()
            .withf(|_, item_id: &str| item_id == "parent-item-id")
            .returning(|_, item_id| {
                let mut item = Item::new_project_item("p1", "Party");
                item.id = item_id.to_string();
                if let Some(schedule) = item.item_type.schedule_mut() {
                    schedule.due_date = Some(occurrence_date());
                }
                Ok(item)
            });
        items_mock.expect_get_by_project().returning(|_, item_id| {
            let mut item = Item::new_project_item("p1", "Book venue");
            item.id = item_id.to_string();
            Ok(item)
        });
        items_mock.expect_list_children().returning(|_| Ok(vec![]));
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);

        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let item = get_or_materialize_child_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "c1",
            occurrence_date(),
            0,
        )
        .await
        .expect("should materialize the sub-item");

        assert_eq!(item.id, "child-item-id");
    }

    #[tokio::test]
    async fn returns_the_existing_sub_item_when_already_materialized() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series_child()
            .returning(|_| Ok(child("c1", "Book venue", 30)));
        series_mock
            .expect_get_series()
            .returning(|_| Ok(task_series()));
        series_mock
            .expect_get_child_occurrence()
            .returning(|_, date| {
                Ok(Some(SeriesChildOccurrence {
                    child_id: "c1".to_string(),
                    occurrence_date: date,
                    item_id: "existing-child".to_string(),
                }))
            });
        // Nothing is created and the parent occurrence is never touched.
        series_mock
            .expect_record_materialized_child_occurrence()
            .times(0);
        series_mock.expect_record_materialized_occurrence().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);

        let mut items_mock = MockItemRepo::new();
        items_mock.expect_create().times(0);
        items_mock
            .expect_get_by_project()
            .withf(|project_id: &str, item_id: &str| {
                project_id == "p1" && item_id == "existing-child"
            })
            .returning(|_, _| Ok(Item::new_project_item("p1", "Book venue")));
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);

        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let item = get_or_materialize_child_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "c1",
            occurrence_date(),
            0,
        )
        .await
        .expect("should return the existing sub-item");

        assert_eq!(item.name, "Book venue");
    }

    #[tokio::test]
    async fn rejects_materializing_a_sub_item_on_an_event_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series_child()
            .returning(|_| Ok(child("c1", "Book venue", 30)));
        // series("p1") defaults to ItemKind::Event.
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_get_child_occurrence()
            .returning(|_, _| Ok(None));
        // Rejected before the parent occurrence is materialized as a side effect.
        series_mock.expect_record_materialized_occurrence().times(0);
        series_mock
            .expect_record_materialized_child_occurrence()
            .times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let projects: Arc<dyn ProjectRepo> = Arc::new(MockProjectRepo::new());
        let mut items_mock = MockItemRepo::new();
        items_mock.expect_create().times(0);
        let repo: Arc<dyn ItemRepo> = Arc::new(items_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        let result = get_or_materialize_child_occurrence(
            &repo,
            &projects,
            &teams,
            &series_repo,
            &no_op_reminders(),
            "owner1",
            "c1",
            occurrence_date(),
            0,
        )
        .await;

        assert!(matches!(result, Err(ItemError::Invalid(_))));
    }

    /// The completion guard's own unit — `validate_completable` reaches it only for an item
    /// that is itself a materialized occurrence.
    #[tokio::test]
    async fn completion_is_blocked_while_a_sub_item_is_still_virtual() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock.expect_list_series_children().returning(|_| {
            Ok(vec![
                child("c1", "Book venue", 30),
                child("c2", "Send invites", 14),
            ])
        });
        series_mock
            .expect_list_child_occurrences_for_series()
            .returning(move |_, _, _| {
                Ok(vec![SeriesChildOccurrence {
                    child_id: "c1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: "venue-item".to_string(),
                }])
            });
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let result =
            require_child_occurrences_materialized(&series_repo, "s1", occurrence_date()).await;

        match result {
            // Names the outstanding sub-item — the row checkbox materializes and completes in
            // one click, so this message is all the user gets.
            Err(ItemError::Invalid(message)) => assert!(
                message.contains("Send invites") && !message.contains("Book venue"),
                "unexpected message: {message}"
            ),
            other => panic!("expected the guard to block, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn completion_is_allowed_once_every_sub_item_is_materialized() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_list_series_children()
            .returning(|_| Ok(vec![child("c1", "Book venue", 30)]));
        series_mock
            .expect_list_child_occurrences_for_series()
            .returning(move |_, _, _| {
                Ok(vec![SeriesChildOccurrence {
                    child_id: "c1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: "venue-item".to_string(),
                }])
            });
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        require_child_occurrences_materialized(&series_repo, "s1", occurrence_date())
            .await
            .expect("every definition is materialized for this cycle");
    }

    /// Materialized-but-*incomplete* is deliberately not this guard's job — that is an ordinary
    /// structural child, already blocked by `has_incomplete_children` in
    /// `service::items`/`team_items`, which is why this needs no `ItemRepo`.
    #[tokio::test]
    async fn completion_guard_is_a_cheap_no_op_for_a_series_with_no_sub_items() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_list_series_children()
            .returning(|_| Ok(vec![]));
        series_mock
            .expect_list_child_occurrences_for_series()
            .times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        require_child_occurrences_materialized(&series_repo, "s1", occurrence_date())
            .await
            .expect("a series with no sub-items never blocks");
    }

    #[tokio::test]
    async fn unlink_deleted_child_occurrence_reverts_the_cycle_to_virtual() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_child_occurrence_by_item_id()
            .withf(|item_id: &str| item_id == "venue-item")
            .returning(|_| {
                Ok(Some(SeriesChildOccurrence {
                    child_id: "c1".to_string(),
                    occurrence_date: occurrence_date(),
                    item_id: "venue-item".to_string(),
                }))
            });
        // Un-materializes rather than excluding — the definition survives, so the sub-item
        // reappears as virtual and still blocks its parent.
        series_mock
            .expect_delete_child_occurrence()
            .withf(|child_id: &str, date: &DateTime<Utc>| {
                child_id == "c1" && *date == occurrence_date()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        series_mock.expect_delete_series_child().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        unlink_deleted_child_occurrence(&series_repo, "venue-item")
            .await
            .expect("should un-materialize the sub-item's cycle");
    }

    #[tokio::test]
    async fn unlink_deleted_child_occurrence_is_a_no_op_for_an_ordinary_item() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_find_child_occurrence_by_item_id()
            .returning(|_| Ok(None));
        series_mock.expect_delete_child_occurrence().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        unlink_deleted_child_occurrence(&series_repo, "some-task")
            .await
            .expect("a plain item is a cheap no-op");
    }

    #[tokio::test]
    async fn duplicate_series_copies_sub_item_definitions_onto_the_copy() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(task_series()));
        series_mock
            .expect_create_series()
            .times(1)
            .returning(|_| Ok("s2".to_string()));
        series_mock
            .expect_list_rotation_members()
            .returning(|_| Ok(Vec::new()));
        series_mock
            .expect_list_series_children()
            .withf(|series_id: &str| series_id == "s1")
            .returning(|_| Ok(vec![child("c1", "Book venue", 30)]));
        series_mock
            .expect_create_series_child()
            .withf(|c: &ItemSeriesChild| {
                c.series_id == "s2" && c.name == "Book venue" && c.days_before == 30
            })
            .times(1)
            .returning(|_| Ok("c2".to_string()));
        // The copy is a fresh series with nothing settled — per-cycle materialization state
        // is deliberately not carried over, same as `item_occurrences`.
        series_mock
            .expect_record_materialized_child_occurrence()
            .times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);

        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        let projects: Arc<dyn ProjectRepo> = Arc::new(projects_mock);
        let teams: Arc<dyn TeamRepo> = Arc::new(MockTeamRepo::new());

        duplicate_series(&projects, &teams, &series_repo, "owner1", "s1")
            .await
            .expect("owner should be able to duplicate the series");
    }

    // --- Stage 4: sub-item definition CRUD ---

    /// Every definition CRUD function resolves its series through the project first, so each
    /// test needs the same personal-project membership pair.
    fn owner_project_repos() -> (Arc<dyn ProjectRepo>, Arc<dyn TeamRepo>) {
        let mut projects_mock = MockProjectRepo::new();
        projects_mock
            .expect_get()
            .returning(|_| Ok(personal_project()));
        (Arc::new(projects_mock), Arc::new(MockTeamRepo::new()))
    }

    fn child_params(name: &str, days_before: i32) -> SeriesChildParams {
        SeriesChildParams {
            name: name.to_string(),
            description: None,
            days_before,
            priority: None,
        }
    }

    #[tokio::test]
    async fn create_series_child_appends_after_the_highest_sort_order() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(task_series()));
        series_mock.expect_list_series_children().returning(|_| {
            let mut existing = child("c1", "Book venue", 30);
            existing.sort_order = 4;
            Ok(vec![existing])
        });
        series_mock
            .expect_create_series_child()
            .withf(|c: &ItemSeriesChild| {
                c.series_id == "s1" && c.name == "Send invites" && c.sort_order == 5
            })
            .times(1)
            .returning(|_| Ok("c2".to_string()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let (projects, teams) = owner_project_repos();

        create_series_child(
            &projects,
            &teams,
            &series_repo,
            "owner1",
            "s1",
            // Leading/trailing whitespace is trimmed on the way in, same as `create_series`.
            child_params("  Send invites  ", 14),
        )
        .await
        .expect("owner should be able to add a sub-item");
    }

    #[tokio::test]
    async fn create_series_child_rejects_an_event_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        // `series("p1")` is Event-typed — an Event item can never have children at all
        // (`Item::validate`), so an Event series must never carry sub-item definitions.
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock.expect_create_series_child().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let (projects, teams) = owner_project_repos();

        let err = create_series_child(
            &projects,
            &teams,
            &series_repo,
            "owner1",
            "s1",
            child_params("Book venue", 30),
        )
        .await
        .expect_err("an Event series has no sub-items");
        assert!(matches!(err, ItemError::Invalid(msg) if msg.contains("TASK series")));
    }

    #[tokio::test]
    async fn create_series_child_rejects_a_negative_days_before() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(task_series()));
        series_mock.expect_create_series_child().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let (projects, teams) = owner_project_repos();

        // `days_before` is stored non-negative and negated into `due_offset_days`, which
        // `Item::validate` rejects when positive — so a negative lead time here would
        // materialize into an item that can't be written at all.
        let err = create_series_child(
            &projects,
            &teams,
            &series_repo,
            "owner1",
            "s1",
            child_params("Book venue", -1),
        )
        .await
        .expect_err("a sub-item can't fall after its own occurrence");
        assert!(matches!(err, ItemError::Invalid(msg) if msg.contains("days before")));
    }

    #[tokio::test]
    async fn create_series_child_rejects_an_out_of_range_priority() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(task_series()));
        series_mock.expect_create_series_child().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let (projects, teams) = owner_project_repos();

        let mut params = child_params("Book venue", 30);
        params.priority = Some(9);
        let err = create_series_child(&projects, &teams, &series_repo, "owner1", "s1", params)
            .await
            .expect_err("priority is 1-4, same range Item::validate enforces");
        assert!(matches!(err, ItemError::Invalid(msg) if msg.contains("between 1 and 4")));
    }

    #[tokio::test]
    async fn update_series_child_carries_the_current_sort_order_forward() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(task_series()));
        series_mock.expect_get_series_child().returning(|_| {
            let mut existing = child("c1", "Book venue", 30);
            existing.sort_order = 7;
            Ok(existing)
        });
        series_mock
            .expect_update_series_child()
            .withf(|child_id: &str, c: &ItemSeriesChild| {
                child_id == "c1"
                    && c.name == "Book the venue"
                    && c.days_before == 45
                    // Position isn't an authored field, so an edit never reorders the panel.
                    && c.sort_order == 7
                    // Full replace, this module's usual round-trip convention: an omitted
                    // priority clears the stored one rather than preserving it.
                    && c.priority.is_none()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let (projects, teams) = owner_project_repos();

        update_series_child(
            &projects,
            &teams,
            &series_repo,
            "owner1",
            "s1",
            "c1",
            child_params("Book the venue", 45),
        )
        .await
        .expect("owner should be able to edit a sub-item");
    }

    #[tokio::test]
    async fn update_series_child_rejects_a_definition_from_another_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(task_series()));
        series_mock.expect_get_series_child().returning(|_| {
            let mut other = child("c1", "Book venue", 30);
            other.series_id = "s2".to_string();
            Ok(other)
        });
        series_mock.expect_update_series_child().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let (projects, teams) = owner_project_repos();

        let err = update_series_child(
            &projects,
            &teams,
            &series_repo,
            "owner1",
            "s1",
            "c1",
            child_params("Book the venue", 45),
        )
        .await
        .expect_err("a definition is only editable through its own series");
        assert!(matches!(err, ItemError::NotFound));
    }

    #[tokio::test]
    async fn delete_series_child_rejects_a_definition_from_another_series() {
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(task_series()));
        series_mock.expect_get_series_child().returning(|_| {
            let mut other = child("c1", "Book venue", 30);
            other.series_id = "s2".to_string();
            Ok(other)
        });
        series_mock.expect_delete_series_child().times(0);
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let (projects, teams) = owner_project_repos();

        let err = delete_series_child(&projects, &teams, &series_repo, "owner1", "s1", "c1")
            .await
            .expect_err("a definition is only deletable through its own series");
        assert!(matches!(err, ItemError::NotFound));
    }

    #[tokio::test]
    async fn delete_series_child_still_works_on_an_event_series() {
        // A series' kind is immutable now, so this state is only reachable for a row written
        // before that guard landed — a Task series flipped to Event with definitions still
        // attached. They're inert (`fan_out_child_occurrences` skips non-Task series) but must
        // stay removable, so delete deliberately skips the Task check create/update apply.
        let mut series_mock = MockItemSeriesRepo::new();
        series_mock
            .expect_get_series()
            .returning(|_| Ok(series("p1")));
        series_mock
            .expect_get_series_child()
            .returning(|_| Ok(child("c1", "Book venue", 30)));
        series_mock
            .expect_delete_series_child()
            .withf(|child_id: &str| child_id == "c1")
            .times(1)
            .returning(|_| Ok(()));
        let series_repo: Arc<dyn ItemSeriesRepo> = Arc::new(series_mock);
        let (projects, teams) = owner_project_repos();

        delete_series_child(&projects, &teams, &series_repo, "owner1", "s1", "c1")
            .await
            .expect("an inert definition must still be removable");
    }
}
