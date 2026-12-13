use crate::auth::AuthUser;
use crate::domain::item::ItemKind;
use crate::service::error::ItemError;
use crate::service::item_series::{
    self as item_series_service, CreateItemSeriesParams, UpdateItemSeriesParams,
};
use crate::service::projects::{self as project_service};
use crate::storage::sqlite::{
    ItemDependencyRepo, ItemRepo, ItemSeriesRepo, ProjectRepo, ReminderRepo, TeamRepo, UserRepo,
};
use crate::web_ui::list_filters::ListFilters;
use crate::web_ui::nav::{self, ActiveContext, SidebarSection};
use crate::web_ui::project_item_series::templates::*;
use crate::web_ui::project_item_series::{
    combine_local_to_utc, end_of_day, non_empty, render, start_of_day,
};
use crate::web_ui::project_tasks::{active_member_options, list_filters_from_parts, names_for};
use crate::web_ui::{TzOffset, format_display_date, hx_redirect, to_local};
use askama::Template;
use axum::extract::{Extension, Form, Path, Query};
use axum::http::HeaderMap;
use axum::http::header::HeaderName;
use axum::response::{Html, IntoResponse, Redirect, Response};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Arc;

fn active_context(project_id: &str) -> ActiveContext {
    ActiveContext::Project(project_id.to_string())
}

/// Stage B of `docs/unify-virtual-materialized-occurrences-plan.md` — Skip/Unskip act on a
/// single occurrence but are wired identically onto five different screens (Tasks list/
/// calendar (retired), the Calendar screen's list/calendar, Events calendar), each showing a
/// different slice of
/// the project. Rather than teaching this generic series-scoped route how to render a
/// fragment matching whichever screen the request came from, this redirects back to
/// `HX-Current-URL` — the URL htmx automatically sends on every request — so the origin
/// screen simply re-renders itself with the mutation already applied. Falls back to the
/// series list if the header is somehow absent (a non-htmx request).
fn redirect_to_current_page(headers: &HeaderMap, project_id: &str) -> Response {
    let location = headers
        .get("hx-current-url")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| format!("/web/projects/{project_id}/series"));
    hx_redirect(location)
}

/// Stage C of `docs/unify-virtual-materialized-occurrences-plan.md` — the deferred-
/// materialization detail page: `GET /projects/:project_id/series/:series_id/occurrences/
/// :occurrence_ts`, sharing its path with the existing POST materialize route below. No side
/// effect — never calls `get_or_materialize_occurrence`. If `occurrence_date` is already
/// materialized, redirects to the item's real, permanent detail URL (`/tasks/{id}` or
/// `/events/{id}`, via `project_calendar::detail_url`) rather than rendering anything here —
/// this route only ever renders a synthesized view for a still-`Virtual`/`Skipped`
/// occurrence. Otherwise dispatches to the Task- or Event-flavored renderer by
/// `series.item_type` (an `ItemSeries` is restricted to one of those two kinds — see
/// `ItemSeries::item_type`'s doc comment).
pub async fn project_item_series_occurrence_detail_page(
    Path((project_id, series_id, occurrence_ts)): Path<(String, String, i64)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(repo): Extension<Arc<dyn ItemRepo>>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    TzOffset(tz): TzOffset,
) -> Result<Response, ItemError> {
    let series = item_series_service::get_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
    )
    .await?;
    if series.project_id != project_id {
        return Err(ItemError::NotFound);
    }
    let occurrence_date = DateTime::<Utc>::from_timestamp(occurrence_ts, 0)
        .ok_or_else(|| ItemError::Invalid("invalid occurrence timestamp".to_string()))?;
    let occurrence = item_series
        .get_occurrence(&series_id, occurrence_date)
        .await?;
    if let Some(item_id) = occurrence.as_ref().and_then(|o| o.item_id.clone()) {
        let item =
            crate::service::project_items::get_project_item_unchecked(&repo, &project_id, &item_id)
                .await?;
        return Ok(Redirect::to(&crate::web_ui::project_calendar::detail_url(
            &item,
            &project_id,
        ))
        .into_response());
    }
    let is_skipped = occurrence.map(|o| o.is_exdate).unwrap_or(false);
    match series.item_type {
        ItemKind::Task => Ok(
            crate::web_ui::project_tasks::handlers::render_series_occurrence_detail_page(
                &projects,
                &teams,
                &item_series,
                &auth_user,
                &project_id,
                &series,
                occurrence_date,
                is_skipped,
                tz,
            )
            .await?
            .into_response(),
        ),
        ItemKind::Event => Ok(
            crate::web_ui::project_events::handlers::render_series_occurrence_detail_page(
                &projects,
                &auth_user,
                &project_id,
                &series,
                occurrence_date,
                is_skipped,
                tz,
            )
            .await?
            .into_response(),
        ),
        _ => Err(ItemError::NotFound),
    }
}

/// The edit-page counterpart to `project_item_series_occurrence_detail_page` — same no-side-
/// effect/redirect-if-materialized/dispatch-by-item_type shape, `GET .../occurrences/
/// :occurrence_ts/edit`. Redirects to the real item's own `/edit` page once materialized,
/// same as the detail route redirects to its own real page.
pub async fn project_item_series_occurrence_edit_page(
    Path((project_id, series_id, occurrence_ts)): Path<(String, String, i64)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(repo): Extension<Arc<dyn ItemRepo>>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    TzOffset(tz): TzOffset,
) -> Result<Response, ItemError> {
    let series = item_series_service::get_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
    )
    .await?;
    if series.project_id != project_id {
        return Err(ItemError::NotFound);
    }
    let occurrence_date = DateTime::<Utc>::from_timestamp(occurrence_ts, 0)
        .ok_or_else(|| ItemError::Invalid("invalid occurrence timestamp".to_string()))?;
    let occurrence = item_series
        .get_occurrence(&series_id, occurrence_date)
        .await?;
    if let Some(item_id) = occurrence.as_ref().and_then(|o| o.item_id.clone()) {
        let item =
            crate::service::project_items::get_project_item_unchecked(&repo, &project_id, &item_id)
                .await?;
        let edit_url = format!(
            "{}/edit",
            crate::web_ui::project_calendar::detail_url(&item, &project_id,)
        );
        return Ok(Redirect::to(&edit_url).into_response());
    }
    if occurrence.map(|o| o.is_exdate).unwrap_or(false) {
        // Nothing to edit on a skipped occurrence — mirrors the detail page's own
        // Edit-link omission for the skipped case.
        return Err(ItemError::NotFound);
    }
    match series.item_type {
        ItemKind::Task => Ok(
            crate::web_ui::project_tasks::handlers::render_series_occurrence_edit_page(
                &projects,
                &teams,
                &item_series,
                &auth_user,
                &project_id,
                &series,
                occurrence_date,
                tz,
            )
            .await?
            .into_response(),
        ),
        ItemKind::Event => Ok(
            crate::web_ui::project_events::handlers::render_series_occurrence_edit_page(
                &projects,
                &auth_user,
                &project_id,
                &series,
                occurrence_date,
                tz,
            )
            .await?
            .into_response(),
        ),
        _ => Err(ItemError::NotFound),
    }
}

pub async fn project_item_series_page(
    Path(project_id): Path<String>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    TzOffset(tz): TzOffset,
) -> Result<Html<String>, ItemError> {
    let series = item_series_service::list_series_for_project(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &project_id,
    )
    .await?;
    let project =
        project_service::get_project(&projects, &teams, &project_id, &auth_user.user_id).await?;
    let member_names = match &project.team_id {
        Some(team_id) => names_for(&teams, team_id, &auth_user.user_id).await?,
        None => HashMap::new(),
    };
    let mut rows = Vec::with_capacity(series.len());
    for s in &series {
        // Stage 4 of docs/assignment-rotation-plan.md: resolves to the series' fixed
        // assignee, or — for a rotating series — the current occurrence's computed
        // rotation assignee (open question 4).
        let assignee_id = item_series_service::current_series_assignee(&item_series, s, tz).await?;
        let assignee_name = assignee_id.and_then(|id| member_names.get(&id).cloned());
        // One extra query per series, alongside `current_series_assignee`'s own — this page has
        // always been per-series rather than batched.
        let child_count = item_series.list_series_children(&s.id).await?.len();
        rows.push(
            ProjectItemSeriesRow::from_series(s, tz, assignee_name, child_count)
                .render()
                .map_err(ItemError::from)?,
        );
    }
    let nav_html = nav::build_nav_html(
        &projects,
        &auth_user.user_id,
        active_context(&project_id),
        SidebarSection::ItemSeries,
    )
    .await?;
    render(ProjectItemSeriesListPageTemplate {
        project_id,
        rows,
        nav_html,
    })
}

pub async fn new_project_item_series_page(
    Path(project_id): Path<String>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
) -> Result<Html<String>, ItemError> {
    let project =
        project_service::get_project(&projects, &teams, &project_id, &auth_user.user_id).await?;
    let is_team_project = project.team_id.is_some();
    let (assignee_options, is_team_admin) = match &project.team_id {
        Some(team_id) => (
            active_member_options(&teams, team_id, &auth_user.user_id).await?,
            project_service::is_project_admin(&projects, &teams, &project_id, &auth_user.user_id)
                .await,
        ),
        None => (Vec::new(), false),
    };
    let nav_html = nav::build_nav_html(
        &projects,
        &auth_user.user_id,
        active_context(&project_id),
        SidebarSection::ItemSeries,
    )
    .await?;
    render(NewProjectItemSeriesPageTemplate {
        project_id,
        nav_html,
        is_team_project,
        assignee_options,
        is_team_admin,
    })
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateItemSeriesForm {
    name: String,
    description: Option<String>,
    item_type: String,
    event_type: Option<String>,
    recurrence: String,
    anchor_date: String,
    anchor_time: Option<String>,
    /// A `<select>` of "" (the default) / "COMPLETION" — see `ItemSeries::basis`'s doc
    /// comment. A blank selection submits as `Some("")`; normalized to `None` via
    /// `non_empty` at each call site below, same convention as `description`/`event_type`.
    basis: Option<String>,
    /// Only present/honored server-side on a team-backed project, Task-typed series —
    /// see `service::item_series::resolve_series_assignment`'s own gate.
    assigned_to_user_id: Option<String>,
    /// Stage 4 of docs/assignment-rotation-plan.md — the Fixed/Rotate radio toggle.
    /// `"rotate"` selects the checkbox group below; anything else (including absent,
    /// which can't actually happen since one radio is always `checked`) is treated as
    /// Fixed, matching this module's other liberal-parsing form fields.
    assignment_mode: Option<String>,
    /// The checkbox group's real submission — a comma-joined string of member ids, kept
    /// in sync with the (unnamed) checkboxes by this form's own `<script>`. Not a
    /// repeatable `<input name="rotationUserIds">` per box: axum 0.6's `Form` extractor
    /// (`serde_urlencoded`) can't deserialize repeated same-named keys into a `Vec` —
    /// confirmed via a live smoke test, a duplicate-key POST still 422s "expected a
    /// sequence." Only read when `assignment_mode == "rotate"`. An empty string while in
    /// Rotate mode (hidden field present but blank) becomes `Some(vec![])` below, which
    /// `resolve_series_assignment` rejects as ambiguous with "clear the rotation,"
    /// rather than silently doing nothing.
    rotation_user_ids: Option<String>,
    /// Same team-project/Task-series-only caveat as `assigned_to_user_id`; additionally
    /// silently dropped server-side unless the requester is that project's admin.
    points: Option<String>,
    /// 1 (highest) through 4 (lowest); empty clears it. Task-series-only, but — unlike
    /// `points`/`assigned_to_user_id` — not team-backed-project-only and not
    /// admin-gated. See root CLAUDE.md's Priority section.
    priority: Option<String>,
}

/// Stage 4 of docs/assignment-rotation-plan.md — turns the form's `assignmentMode`
/// radio + the two candidate field groups into the `(assigned_to_user_id,
/// rotation_user_ids)` pair `Create/UpdateItemSeriesParams` expects. Shared by the
/// create and update handlers below.
fn resolve_assignment_mode_fields(
    form: &CreateItemSeriesForm,
) -> (Option<String>, Option<Vec<String>>) {
    if form.assignment_mode.as_deref() == Some("rotate") {
        let ids = form
            .rotation_user_ids
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        (None, Some(ids))
    } else {
        (non_empty(&form.assigned_to_user_id), None)
    }
}

fn parse_item_type(raw: &str) -> Result<ItemKind, ItemError> {
    match raw {
        "TASK" => Ok(ItemKind::Task),
        "EVENT" => Ok(ItemKind::Event),
        _ => Err(ItemError::Invalid(
            "itemType must be TASK or EVENT".to_string(),
        )),
    }
}

/// A Task series' anchor is a due date, which defaults a bare (no-time) input to
/// end-of-day — matching `due_date`'s own convention (CLAUDE.md's Scheduled start/end
/// section) rather than `scheduled_date`'s start-of-day default an Event series still
/// uses.
fn anchor_default_time(item_type: ItemKind) -> chrono::NaiveTime {
    if item_type == ItemKind::Task {
        end_of_day()
    } else {
        start_of_day()
    }
}

/// The Repeat/Anchor fields' live preview query. The preview element includes its form but
/// narrows it with `hx-params` to just these four, so a long description never rides along
/// in the GET URL.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchedulePreviewQuery {
    recurrence: Option<String>,
    anchor_date: Option<String>,
    anchor_time: Option<String>,
    item_type: Option<String>,
}

/// How many upcoming dates the preview lists.
const PREVIEW_COUNT: usize = 3;

/// `GET /web/projects/{project_id}/series/preview`: what saving the New/Edit series form's
/// Repeat and Anchor fields would store (`item_series_service::preview_schedule`). The
/// anchor is resolved exactly as the save handlers resolve it: same `combine_local_to_utc`,
/// same Kind-dependent default time. No membership check: it reads no project data. An empty
/// Repeat field renders nothing, so a fresh New form doesn't open on an error.
pub async fn project_item_series_schedule_preview(
    Path(_project_id): Path<String>,
    TzOffset(tz): TzOffset,
    Query(q): Query<SchedulePreviewQuery>,
) -> Result<Html<String>, ItemError> {
    let recurrence = non_empty(&q.recurrence);
    let Some(recurrence) = recurrence else {
        return render(SchedulePreviewTemplate::default());
    };
    let item_type = q
        .item_type
        .as_deref()
        .and_then(|t| parse_item_type(t).ok())
        .unwrap_or(ItemKind::Task);
    let anchor_time = non_empty(&q.anchor_time);
    let anchor = q.anchor_date.as_deref().and_then(|d| {
        combine_local_to_utc(
            d.trim(),
            anchor_time.as_deref(),
            tz,
            anchor_default_time(item_type),
        )
    });
    // Without an anchor there's nothing to snap or list from, but the parse still runs so
    // a typo is caught before the anchor is filled in. Any instant works for that; the
    // dates computed from it are discarded.
    let preview = item_series_service::preview_schedule(
        &recurrence,
        anchor.unwrap_or_else(Utc::now),
        Utc::now(),
        PREVIEW_COUNT,
        tz,
    );
    let template = match preview {
        Err(ItemError::Invalid(message)) => SchedulePreviewTemplate {
            error: Some(message),
            ..Default::default()
        },
        Err(e) => return Err(e),
        Ok(p) => {
            let with_time = anchor_time.is_some() || p.has_time_override;
            let label = |d: DateTime<Utc>| format_display_date(to_local(d, tz), with_time);
            SchedulePreviewTemplate {
                recurrence: Some(p.recurrence),
                has_anchor: anchor.is_some(),
                moved_anchor_label: (anchor.is_some() && p.anchor_moved)
                    .then(|| label(p.anchor_date)),
                upcoming_labels: if anchor.is_some() {
                    p.upcoming.into_iter().map(label).collect()
                } else {
                    Vec::new()
                },
                error: None,
            }
        }
    };
    render(template)
}

pub async fn create_project_item_series_form(
    Path(project_id): Path<String>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    TzOffset(tz): TzOffset,
    Form(form): Form<CreateItemSeriesForm>,
) -> Result<Response, ItemError> {
    let basis = non_empty(&form.basis);
    let item_type = parse_item_type(&form.item_type)?;
    let anchor_date = combine_local_to_utc(
        form.anchor_date.trim(),
        form.anchor_time.as_deref(),
        tz,
        anchor_default_time(item_type),
    )
    .ok_or_else(|| ItemError::Invalid("anchor date is required".to_string()))?;
    let (assigned_to_user_id, rotation_user_ids) = resolve_assignment_mode_fields(&form);

    item_series_service::create_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        CreateItemSeriesParams {
            project_id: project_id.clone(),
            name: form.name.trim().to_string(),
            description: non_empty(&form.description),
            event_type: non_empty(&form.event_type),
            recurrence: form.recurrence.trim().to_string(),
            anchor_date,
            item_type,
            basis,
            assigned_to_user_id,
            rotation_user_ids,
            points: form
                .points
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse().ok()),
            priority: form
                .priority
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse().ok()),
        },
        tz,
    )
    .await?;

    Ok((
        [(
            HeaderName::from_static("hx-redirect"),
            format!("/web/projects/{project_id}/series"),
        )],
        Html(String::new()),
    )
        .into_response())
}

/// Stage 5 of docs/recurring-events-virtual-occurrences-rough-plan.md — the "click a virtual
/// occurrence" affordance. Materializes `(series_id, occurrence_ts)` into a real item (or
/// returns the existing one if already materialized) and redirects to its detail page.
///
/// The redirect target depends on the materialized item's own kind, via
/// `project_calendar::detail_url` — Stage 7c added Task-typed series, so this route is no
/// longer Event-only, and reusing the Calendar screen's existing kind-to-URL mapping keeps this in
/// sync with every other screen's own routing rather than hand-rolling a narrower one here.
///
/// The `get_series` + project_id match check below is defense-in-depth for predictability,
/// not strictly required for security: `get_or_materialize_occurrence` already resolves
/// everything off `series.project_id` internally regardless of what's in the URL. But every
/// sibling project-scoped detail route 404s on a project_id/resource mismatch rather than
/// silently acting on a different project, and this route should behave the same way.
pub async fn materialize_project_item_series_occurrence_form(
    Path((project_id, series_id, occurrence_ts)): Path<(String, String, i64)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(repo): Extension<Arc<dyn ItemRepo>>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    Extension(reminders): Extension<Arc<dyn ReminderRepo>>,
    TzOffset(tz): TzOffset,
) -> Result<Response, ItemError> {
    let series = item_series_service::get_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
    )
    .await?;
    if series.project_id != project_id {
        return Err(ItemError::NotFound);
    }

    let occurrence_date = DateTime::<Utc>::from_timestamp(occurrence_ts, 0)
        .ok_or_else(|| ItemError::Invalid("invalid occurrence timestamp".to_string()))?;

    let item = item_series_service::get_or_materialize_occurrence(
        &repo,
        &projects,
        &teams,
        &item_series,
        &reminders,
        &auth_user.user_id,
        &series_id,
        occurrence_date,
        tz,
    )
    .await?;

    Ok((
        [(
            HeaderName::from_static("hx-redirect"),
            crate::web_ui::project_calendar::detail_url(&item, &project_id),
        )],
        Html(String::new()),
    )
        .into_response())
}

/// Query param shared by Skip/Unskip below — set by `ProjectTaskVirtualRow::from_occurrence`
/// (only the flat Tasks list, never the calendar day panel or any other screen's own row
/// template) via a URL-baked `?view=tasks-list` suffix, per its doc comment. See the archived
/// "extend confirm-then-fade to virtual occurrences" entry (2026-08-21).
/// `AllProjectsTaskVirtualRow`/`AllProjectsEventVirtualRow::from_occurrence` bake the analogous
/// `?view=all-tasks`/`?view=all-events` suffixes for the two cross-project screens
/// (`docs/all-projects-landing-plan.md` Stage 4).
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OccurrenceRowActionQuery {
    view: Option<String>,
    show_complete: Option<String>,
    /// Stage 2 of `docs/list-filtering-plan.md` — see `project_tasks::handlers::
    /// OccurrenceRowActionQuery`'s identical fields/rationale; consumed by both the
    /// `view=tasks-list` and `view=all-tasks` branches below (ignored by `view=all-events`,
    /// which has no `ListFilters` concept — Events aren't completable).
    assigned_to: Option<String>,
    due_date: Option<String>,
    schedule: Option<String>,
    recurring: Option<String>,
    priority: Option<String>,
    /// Only meaningful alongside `view=all-tasks` — see `project_tasks::handlers::
    /// OccurrenceRowActionQuery::project`'s identical rationale.
    project: Option<String>,
}

/// Stage 6 of docs/recurring-events-virtual-occurrences-rough-plan.md — the "Skip" button
/// wired onto occurrences (Tasks list/calendar, the Calendar screen's list/calendar, Events
/// calendar; see
/// each screen's own row/entry template). As of Stage B of
/// `docs/unify-virtual-materialized-occurrences-plan.md`, this works whether the occurrence
/// is still virtual or already materialized (`skip_or_delete_series_occurrence` deletes the
/// materialized item first, if there is one).
///
/// Every screen except the flat Tasks list still redirects back to the calling screen
/// (`redirect_to_current_page`) rather than returning an empty in-place-removal response, since
/// a skipped occurrence now stays visible (struck through, with an Unskip button) rather than
/// disappearing — that whole-page `HX-Redirect` is a real, if blunt, way to show the struck-
/// through state. The flat Tasks list (`?view=tasks-list`, see `OccurrenceRowActionQuery`)
/// instead rebuilds `#items-list` in place via `project_tasks::list_task_rows_for_project` —
/// skipping a series' current occurrence can advance its cursor to a new current occurrence,
/// which needs a full list rebuild (not a single-row swap) to actually appear. See the archived
/// "extend confirm-then-fade to virtual occurrences" entry (2026-08-21).
///
/// Same defense-in-depth project_id/series match check as materialize, for the same reason.
pub async fn skip_project_item_series_occurrence_form(
    Path((project_id, series_id, occurrence_ts)): Path<(String, String, i64)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(repo): Extension<Arc<dyn ItemRepo>>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(users): Extension<Arc<dyn UserRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    Extension(reminders): Extension<Arc<dyn ReminderRepo>>,
    Extension(item_dependencies): Extension<Arc<dyn ItemDependencyRepo>>,
    TzOffset(tz): TzOffset,
    Query(q): Query<OccurrenceRowActionQuery>,
    headers: HeaderMap,
) -> Result<Response, ItemError> {
    let series = item_series_service::get_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
    )
    .await?;
    if series.project_id != project_id {
        return Err(ItemError::NotFound);
    }

    let occurrence_date = DateTime::<Utc>::from_timestamp(occurrence_ts, 0)
        .ok_or_else(|| ItemError::Invalid("invalid occurrence timestamp".to_string()))?;

    item_series_service::skip_or_delete_series_occurrence(
        &repo,
        &projects,
        &teams,
        &item_series,
        &reminders,
        &item_dependencies,
        &auth_user.user_id,
        &series_id,
        occurrence_date,
        tz,
    )
    .await?;

    if q.view.as_deref() == Some("tasks-list") {
        let filters = list_filters_from_parts(
            &q.show_complete,
            &q.assigned_to,
            &q.due_date,
            &q.schedule,
            &q.recurring,
            &q.priority,
        );
        return Ok(rebuild_tasks_list_response(
            &repo,
            &projects,
            &teams,
            &users,
            &item_series,
            &project_id,
            &auth_user.user_id,
            &filters,
            tz,
            &item_dependencies,
        )
        .await?);
    }
    if q.view.as_deref() == Some("all-tasks") {
        let filters = list_filters_from_parts(
            &q.show_complete,
            &q.assigned_to,
            &q.due_date,
            &q.schedule,
            &q.recurring,
            &q.priority,
        );
        return Ok(rebuild_all_tasks_list_response(
            &repo,
            &projects,
            &users,
            &teams,
            &item_series,
            &auth_user.user_id,
            &filters,
            q.project.as_deref(),
            tz,
        )
        .await?);
    }
    if q.view.as_deref() == Some("all-events") {
        return Ok(rebuild_all_events_list_response(
            &repo,
            &projects,
            &users,
            &item_series,
            &auth_user.user_id,
            tz,
        )
        .await?);
    }
    Ok(redirect_to_current_page(&headers, &project_id))
}

/// Stage B of `docs/unify-virtual-materialized-occurrences-plan.md` — the "Unskip" button
/// wired onto skipped occurrences everywhere `skip_project_item_series_occurrence_form`'s
/// Skip button is (see that handler's doc comment for the redirect/`view=tasks-list`
/// rationale, which this mirrors exactly). Un-materializing was never part of Skip's un-doing
/// here — Skip already leaves a materialized occurrence un-materialized before marking it
/// exdate, so there's nothing for Unskip to re-materialize; it only clears the exdate marker
/// (and, for a Task-typed series, restores the cursor) via
/// `item_series_service::unskip_occurrence`.
pub async fn unskip_project_item_series_occurrence_form(
    Path((project_id, series_id, occurrence_ts)): Path<(String, String, i64)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(repo): Extension<Arc<dyn ItemRepo>>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(users): Extension<Arc<dyn UserRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    Extension(item_dependencies): Extension<Arc<dyn ItemDependencyRepo>>,
    TzOffset(tz): TzOffset,
    Query(q): Query<OccurrenceRowActionQuery>,
    headers: HeaderMap,
) -> Result<Response, ItemError> {
    let series = item_series_service::get_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
    )
    .await?;
    if series.project_id != project_id {
        return Err(ItemError::NotFound);
    }

    let occurrence_date = DateTime::<Utc>::from_timestamp(occurrence_ts, 0)
        .ok_or_else(|| ItemError::Invalid("invalid occurrence timestamp".to_string()))?;

    item_series_service::unskip_occurrence(&item_series, &series_id, occurrence_date, tz).await?;

    if q.view.as_deref() == Some("tasks-list") {
        let filters = list_filters_from_parts(
            &q.show_complete,
            &q.assigned_to,
            &q.due_date,
            &q.schedule,
            &q.recurring,
            &q.priority,
        );
        return Ok(rebuild_tasks_list_response(
            &repo,
            &projects,
            &teams,
            &users,
            &item_series,
            &project_id,
            &auth_user.user_id,
            &filters,
            tz,
            &item_dependencies,
        )
        .await?);
    }
    if q.view.as_deref() == Some("all-tasks") {
        let filters = list_filters_from_parts(
            &q.show_complete,
            &q.assigned_to,
            &q.due_date,
            &q.schedule,
            &q.recurring,
            &q.priority,
        );
        return Ok(rebuild_all_tasks_list_response(
            &repo,
            &projects,
            &users,
            &teams,
            &item_series,
            &auth_user.user_id,
            &filters,
            q.project.as_deref(),
            tz,
        )
        .await?);
    }
    if q.view.as_deref() == Some("all-events") {
        return Ok(rebuild_all_events_list_response(
            &repo,
            &projects,
            &users,
            &item_series,
            &auth_user.user_id,
            tz,
        )
        .await?);
    }
    Ok(redirect_to_current_page(&headers, &project_id))
}

/// The "Skip to next" row action — bulk-catches-up a Task-typed series whose current occurrence
/// has fallen behind schedule, in one click (see `item_series_service::skip_to_next_occurrence`'s
/// doc comment for the mechanism). Series-scoped (no `occurrence_ts` in the path, unlike Skip/
/// Unskip above) since the action always targets whatever the series' *actual* current occurrence
/// is, not whatever date the clicked row happened to carry. Tasks-list screens only (confirmed
/// scope) — only the `tasks-list`/`all-tasks` rebuild branches are wired; `redirect_to_current_page`
/// is kept as a harmless fallback for any other caller, same as Skip/Unskip's own shape.
pub async fn skip_to_next_project_item_series_occurrence_form(
    Path((project_id, series_id)): Path<(String, String)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(repo): Extension<Arc<dyn ItemRepo>>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(users): Extension<Arc<dyn UserRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    Extension(reminders): Extension<Arc<dyn ReminderRepo>>,
    Extension(item_dependencies): Extension<Arc<dyn ItemDependencyRepo>>,
    TzOffset(tz): TzOffset,
    Query(q): Query<OccurrenceRowActionQuery>,
    headers: HeaderMap,
) -> Result<Response, ItemError> {
    let series = item_series_service::get_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
    )
    .await?;
    if series.project_id != project_id {
        return Err(ItemError::NotFound);
    }

    item_series_service::skip_to_next_occurrence(
        &repo,
        &projects,
        &teams,
        &item_series,
        &reminders,
        &item_dependencies,
        &auth_user.user_id,
        &series_id,
        tz,
    )
    .await?;

    if q.view.as_deref() == Some("tasks-list") {
        let filters = list_filters_from_parts(
            &q.show_complete,
            &q.assigned_to,
            &q.due_date,
            &q.schedule,
            &q.recurring,
            &q.priority,
        );
        return Ok(rebuild_tasks_list_response(
            &repo,
            &projects,
            &teams,
            &users,
            &item_series,
            &project_id,
            &auth_user.user_id,
            &filters,
            tz,
            &item_dependencies,
        )
        .await?);
    }
    if q.view.as_deref() == Some("all-tasks") {
        let filters = list_filters_from_parts(
            &q.show_complete,
            &q.assigned_to,
            &q.due_date,
            &q.schedule,
            &q.recurring,
            &q.priority,
        );
        return Ok(rebuild_all_tasks_list_response(
            &repo,
            &projects,
            &users,
            &teams,
            &item_series,
            &auth_user.user_id,
            &filters,
            q.project.as_deref(),
            tz,
        )
        .await?);
    }
    Ok(redirect_to_current_page(&headers, &project_id))
}

/// Shared by the `view=tasks-list` branch of both Skip and Unskip above — rebuilds `#items-list`
/// exactly as `project_tasks::list_task_rows_for_project` would for a fresh page load, with no
/// row singled out for a `Row`-style confirmation badge (unlike
/// `project_tasks::handlers::complete_project_item_series_occurrence_form`'s
/// `just_completed_item_id`): a just-skipped/unskipped occurrence's own struck-through-or-not
/// state change is its confirmation, so there's nothing else to badge.
#[allow(clippy::too_many_arguments)]
async fn rebuild_tasks_list_response(
    repo: &Arc<dyn ItemRepo>,
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
    users: &Arc<dyn UserRepo>,
    item_series: &Arc<dyn ItemSeriesRepo>,
    project_id: &str,
    requester_user_id: &str,
    filters: &ListFilters,
    tz: i32,
    item_dependencies: &Arc<dyn ItemDependencyRepo>,
) -> Result<Response, ItemError> {
    let project =
        project_service::get_project(projects, teams, project_id, requester_user_id).await?;
    let rows = crate::web_ui::project_tasks::list_task_rows_for_project(
        repo,
        teams,
        users,
        item_series,
        project_id,
        project.team_id.as_deref(),
        requester_user_id,
        filters,
        tz,
        item_dependencies,
    )
    .await?;
    Ok(Html(crate::web_ui::project_tasks::items_list_inner_html(&rows)).into_response())
}

/// Shared by the `view=all-tasks` branch of both Skip and Unskip — the cross-project
/// counterpart to `rebuild_tasks_list_response` above, rebuilding `#items-list` via
/// `all_projects_tasks::list_all_projects_task_rows` (every project, not just `project_id`,
/// unless `project_filter` narrows it). `docs/all-projects-landing-plan.md` Stage 4.
#[allow(clippy::too_many_arguments)]
async fn rebuild_all_tasks_list_response(
    repo: &Arc<dyn ItemRepo>,
    projects: &Arc<dyn ProjectRepo>,
    users: &Arc<dyn UserRepo>,
    teams: &Arc<dyn TeamRepo>,
    item_series: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    filters: &ListFilters,
    project_filter: Option<&str>,
    tz: i32,
) -> Result<Response, ItemError> {
    let rows = crate::web_ui::all_projects_tasks::list_all_projects_task_rows(
        repo,
        projects,
        users,
        teams,
        item_series,
        requester_user_id,
        filters,
        project_filter,
        tz,
    )
    .await?;
    Ok(Html(crate::web_ui::project_tasks::items_list_inner_html(&rows)).into_response())
}

/// Shared by the `view=all-events` branch of both Skip and Unskip — the cross-project,
/// Events-screen counterpart to `rebuild_all_tasks_list_response` above, rebuilding
/// `#events-list` via `all_projects_events::list_all_projects_event_rows`. No `show_complete`
/// param (Events have no `complete` concept, unlike Tasks). `docs/all-projects-landing-plan.md`
/// Stage 4.
async fn rebuild_all_events_list_response(
    repo: &Arc<dyn ItemRepo>,
    projects: &Arc<dyn ProjectRepo>,
    users: &Arc<dyn UserRepo>,
    item_series: &Arc<dyn ItemSeriesRepo>,
    requester_user_id: &str,
    tz: i32,
) -> Result<Response, ItemError> {
    let rows = crate::web_ui::all_projects_events::list_all_projects_event_rows(
        repo,
        projects,
        users,
        item_series,
        requester_user_id,
        tz,
    )
    .await?;
    Ok(
        Html(crate::web_ui::all_projects_events::events_list_inner_html(
            &rows,
        ))
        .into_response(),
    )
}

pub async fn edit_project_item_series_page(
    Path((project_id, series_id)): Path<(String, String)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    TzOffset(tz): TzOffset,
) -> Result<Html<String>, ItemError> {
    let series = item_series_service::get_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
    )
    .await?;
    if series.project_id != project_id {
        return Err(ItemError::NotFound);
    }
    let project =
        project_service::get_project(&projects, &teams, &project_id, &auth_user.user_id).await?;
    let is_team_project = project.team_id.is_some();
    let (assignee_options, is_team_admin) = match &project.team_id {
        Some(team_id) => (
            active_member_options(&teams, team_id, &auth_user.user_id).await?,
            project_service::is_project_admin(&projects, &teams, &project_id, &auth_user.user_id)
                .await,
        ),
        None => (Vec::new(), false),
    };
    let local_anchor = to_local(series.anchor_date, tz);
    // Stage 4 of docs/assignment-rotation-plan.md — pre-populates the checkbox group and
    // decides which of the Fixed/Rotate radio buttons starts checked.
    let rotation_user_ids = item_series.list_rotation_members(&series_id).await?;
    let is_rotating = !rotation_user_ids.is_empty();
    let is_task = series.item_type == ItemKind::Task;
    // Task-only, and decided here rather than in the template: a series' kind is fixed at
    // creation, so an Event series can never grow sub-items and there is nothing to render or
    // to query for one.
    let children_html = if is_task {
        render_children_panel_html(
            &item_series,
            &project_id,
            &series_id,
            &auth_user,
            &projects,
            &teams,
        )
        .await?
    } else {
        String::new()
    };
    let nav_html = nav::build_nav_html(
        &projects,
        &auth_user.user_id,
        active_context(&project_id),
        SidebarSection::ItemSeries,
    )
    .await?;
    render(EditProjectItemSeriesPageTemplate {
        project_id,
        series_id,
        nav_html,
        name: series.name,
        description: series.description.unwrap_or_default(),
        is_task,
        recurrence: series.recurrence,
        basis: series.basis.unwrap_or_default(),
        anchor_date: local_anchor.format("%Y-%m-%d").to_string(),
        anchor_time: local_anchor.format("%H:%M").to_string(),
        is_team_project,
        assignee_options,
        assigned_to_user_id: series.assigned_to_user_id,
        is_rotating,
        rotation_user_ids,
        is_team_admin,
        points: series.points,
        priority: series.priority,
        children_html,
    })
}

/// The Sub-items panel, rendered from storage — shared by the edit page above and all three
/// CRUD handlers below, which each return this same `#series-children` fragment so a mutation
/// re-renders the whole list rather than patching one row.
async fn render_children_panel_html(
    item_series: &Arc<dyn ItemSeriesRepo>,
    project_id: &str,
    series_id: &str,
    auth_user: &AuthUser,
    projects: &Arc<dyn ProjectRepo>,
    teams: &Arc<dyn TeamRepo>,
) -> Result<String, ItemError> {
    let children = item_series_service::list_series_children(
        projects,
        teams,
        item_series,
        &auth_user.user_id,
        series_id,
    )
    .await?;
    Ok(SeriesChildrenPanelTemplate {
        project_id: project_id.to_string(),
        series_id: series_id.to_string(),
        children: children.iter().map(SeriesChildView::from_child).collect(),
    }
    .render()?)
}

/// Shared body of the three sub-item CRUD routes: name/description/daysBefore/priority, a full
/// replace on update (this module's usual round-trip convention — an omitted `description`/
/// `priority` clears it rather than preserving what's stored). `daysBefore`/`priority` arrive as
/// strings so a blank submission is distinguishable from a zero; `daysBefore` falls back to 0
/// rather than erroring, matching a sub-item due on the occurrence's own date.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesChildForm {
    name: String,
    description: Option<String>,
    days_before: Option<String>,
    priority: Option<String>,
}

impl SeriesChildForm {
    fn into_params(self) -> item_series_service::SeriesChildParams {
        item_series_service::SeriesChildParams {
            name: self.name,
            description: non_empty(&self.description),
            days_before: non_empty(&self.days_before)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            priority: non_empty(&self.priority).and_then(|s| s.parse().ok()),
        }
    }
}

pub async fn create_project_item_series_child_form(
    Path((project_id, series_id)): Path<(String, String)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    Form(form): Form<SeriesChildForm>,
) -> Result<Html<String>, ItemError> {
    item_series_service::create_series_child(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
        form.into_params(),
    )
    .await?;
    Ok(Html(
        render_children_panel_html(
            &item_series,
            &project_id,
            &series_id,
            &auth_user,
            &projects,
            &teams,
        )
        .await?,
    ))
}

pub async fn update_project_item_series_child_form(
    Path((project_id, series_id, child_id)): Path<(String, String, String)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    Form(form): Form<SeriesChildForm>,
) -> Result<Html<String>, ItemError> {
    item_series_service::update_series_child(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
        &child_id,
        form.into_params(),
    )
    .await?;
    Ok(Html(
        render_children_panel_html(
            &item_series,
            &project_id,
            &series_id,
            &auth_user,
            &projects,
            &teams,
        )
        .await?,
    ))
}

pub async fn delete_project_item_series_child_form(
    Path((project_id, series_id, child_id)): Path<(String, String, String)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
) -> Result<Html<String>, ItemError> {
    item_series_service::delete_series_child(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
        &child_id,
    )
    .await?;
    Ok(Html(
        render_children_panel_html(
            &item_series,
            &project_id,
            &series_id,
            &auth_user,
            &projects,
            &teams,
        )
        .await?,
    ))
}

pub async fn update_project_item_series_form(
    Path((project_id, series_id)): Path<(String, String)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    TzOffset(tz): TzOffset,
    Form(form): Form<CreateItemSeriesForm>,
) -> Result<Response, ItemError> {
    let basis = non_empty(&form.basis);
    let item_type = parse_item_type(&form.item_type)?;
    let anchor_date = combine_local_to_utc(
        form.anchor_date.trim(),
        form.anchor_time.as_deref(),
        tz,
        anchor_default_time(item_type),
    )
    .ok_or_else(|| ItemError::Invalid("anchor date is required".to_string()))?;
    let (assigned_to_user_id, rotation_user_ids) = resolve_assignment_mode_fields(&form);

    item_series_service::update_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
        UpdateItemSeriesParams {
            name: form.name.trim().to_string(),
            description: non_empty(&form.description),
            event_type: non_empty(&form.event_type),
            recurrence: form.recurrence.trim().to_string(),
            anchor_date,
            item_type,
            basis,
            assigned_to_user_id,
            rotation_user_ids,
            points: form
                .points
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse().ok()),
            priority: form
                .priority
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse().ok()),
        },
        tz,
    )
    .await?;

    Ok((
        [(
            HeaderName::from_static("hx-redirect"),
            format!("/web/projects/{project_id}/series"),
        )],
        Html(String::new()),
    )
        .into_response())
}

/// Orphan, not cascade — see `item_series_service::delete_series`'s doc comment. Already-
/// materialized occurrences survive as plain standalone items; only the series row and its
/// `item_occurrences` rows go away.
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSeriesQuery {
    /// Set only by the series' own edit page's Delete button (`edit_page.html`) — the
    /// row-level "⋮" delete already lives on the list page and swaps its own row out in
    /// place; the edit page has no list to swap into, so it needs a full-page redirect back
    /// to the list instead.
    redirect: Option<String>,
}

pub async fn delete_project_item_series_form(
    Path((project_id, series_id)): Path<(String, String)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
    Query(q): Query<DeleteSeriesQuery>,
) -> Result<Response, ItemError> {
    item_series_service::delete_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
    )
    .await?;
    if q.redirect.is_some() {
        return Ok(hx_redirect(format!("/web/projects/{project_id}/series")));
    }
    Ok(Html(String::new()).into_response())
}

pub async fn duplicate_project_item_series_form(
    Path((_project_id, series_id)): Path<(String, String)>,
    Extension(auth_user): Extension<AuthUser>,
    Extension(projects): Extension<Arc<dyn ProjectRepo>>,
    Extension(teams): Extension<Arc<dyn TeamRepo>>,
    Extension(item_series): Extension<Arc<dyn ItemSeriesRepo>>,
) -> Result<Response, ItemError> {
    item_series_service::duplicate_series(
        &projects,
        &teams,
        &item_series,
        &auth_user.user_id,
        &series_id,
    )
    .await?;
    let location = format!("/web/projects/{_project_id}/series");
    Ok(hx_redirect(location))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn preview(recurrence: &str, anchor_date: &str, item_type: &str) -> String {
        let q = SchedulePreviewQuery {
            recurrence: Some(recurrence.to_string()),
            anchor_date: Some(anchor_date.to_string()),
            anchor_time: None,
            item_type: Some(item_type.to_string()),
        };
        project_item_series_schedule_preview(Path("p1".to_string()), TzOffset(0), Query(q))
            .await
            .unwrap()
            .0
    }

    #[tokio::test]
    async fn preview_shows_canonical_rule_and_a_moved_anchor() {
        // Far-future anchor, so "Next" is rooted at the anchor rather than at today.
        let html = preview("Monthly on the second Sunday", "2099-01-01", "TASK").await;
        assert!(html.contains("every month on the 2nd sunday"), "{html}");
        assert!(html.contains("will move to Sun 11 Jan 2099"), "{html}");
        assert!(
            html.contains("Next: Sun 11 Jan 2099 · Sun 8 Feb 2099 · Sun 8 Mar 2099"),
            "{html}"
        );
    }

    #[tokio::test]
    async fn preview_omits_the_move_note_for_an_on_schedule_anchor() {
        let html = preview("every month on the 2nd sunday", "2099-01-11", "EVENT").await;
        assert!(!html.contains("will move"), "{html}");
    }

    #[tokio::test]
    async fn preview_shows_the_parse_error() {
        let html = preview("every month on the 2nd funday", "2099-01-01", "TASK").await;
        assert!(
            html.contains("isn&#39;t a day of the month or a weekday"),
            "{html}"
        );
        let html = preview("every purple", "2099-01-01", "TASK").await;
        assert!(html.contains("unrecognized recurrence"), "{html}");
    }

    #[tokio::test]
    async fn preview_is_empty_for_a_blank_rule_and_asks_for_a_missing_anchor() {
        assert!(preview("  ", "2099-01-01", "TASK").await.trim().is_empty());
        let html = preview("every day", "", "TASK").await;
        assert!(html.contains("Pick an anchor date"), "{html}");
    }
}
