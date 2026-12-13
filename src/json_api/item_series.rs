use super::{internal, not_found, to_domain_item_type, to_sdk_item_type};
use crate::auth::AuthUser;
use crate::domain::item_series::{ItemSeries, ItemSeriesChild};
use crate::service::item_series as item_series_service;
use crate::service::item_series::{
    CreateItemSeriesParams, SeriesChildParams, UpdateItemSeriesParams,
};
use crate::service::items::ItemError;
use crate::service::users::resolve_tz_offset_minutes;
use crate::storage::sqlite::{ItemSeriesRepo, ProjectRepo, TeamRepo, UserRepo};
use std::sync::Arc;
use todo_server_sdk::{error, input, model, output, server, types::DateTime as SmithyDateTime};

fn to_msg(e: ItemError) -> error::PeoplesRepublicOfListsError {
    match e {
        ItemError::NotFound => not_found(),
        ItemError::Invalid(msg) | ItemError::Internal(msg) => internal(msg),
    }
}

fn anchor_from_input(dt: &SmithyDateTime) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(dt.secs(), 0).unwrap_or_default()
}

fn to_summary(series: ItemSeries, rotation_user_ids: Vec<String>) -> model::ItemSeriesSummary {
    model::ItemSeriesSummary {
        series_id: series.id,
        project_id: series.project_id,
        name: series.name,
        description: series.description,
        event_type: series.event_type,
        recurrence: series.recurrence,
        anchor_date: SmithyDateTime::from_secs(series.anchor_date.timestamp()),
        item_type: to_sdk_item_type(series.item_type),
        basis: series.basis,
        assigned_to_user_id: series.assigned_to_user_id,
        rotation_user_ids: (!rotation_user_ids.is_empty()).then_some(rotation_user_ids),
        points: series.points,
        priority: series.priority,
    }
}

/// The "local day" a series write is judged against: which day the anchor snaps onto
/// (`item_series_service::snap_series_anchor`) and where an existing cursor re-aligns
/// (`realigned_cursor`). The request's own `timezoneOffsetMinutes` when the client sent one,
/// as `prl` and the MCP server do, since that's the zone the caller picked the date in.
/// Otherwise the stored profile timezone, and failing that UTC.
async fn request_tz_offset_minutes(
    from_request: Option<i32>,
    users: &Arc<dyn UserRepo>,
    user_id: &str,
) -> i32 {
    match from_request {
        Some(offset) => offset,
        None => resolve_tz_offset_minutes(users, user_id).await,
    }
}

pub async fn create_item_series(
    input: input::CreateItemSeriesInput,
    server::Extension(projects): server::Extension<Arc<dyn ProjectRepo>>,
    server::Extension(teams): server::Extension<Arc<dyn TeamRepo>>,
    server::Extension(item_series): server::Extension<Arc<dyn ItemSeriesRepo>>,
    server::Extension(users): server::Extension<Arc<dyn UserRepo>>,
    server::Extension(auth): server::Extension<AuthUser>,
) -> Result<output::CreateItemSeriesOutput, error::CreateItemSeriesError> {
    let tz_offset_minutes =
        request_tz_offset_minutes(input.timezone_offset_minutes, &users, &auth.user_id).await;
    let series_id = item_series_service::create_series(
        &projects,
        &teams,
        &item_series,
        &auth.user_id,
        CreateItemSeriesParams {
            project_id: input.project_id,
            name: input.name,
            description: input.description,
            event_type: input.event_type,
            recurrence: input.recurrence,
            anchor_date: anchor_from_input(&input.anchor_date),
            item_type: to_domain_item_type(Some(input.item_type)).unwrap(),
            basis: input.basis,
            assigned_to_user_id: input.assigned_to_user_id,
            rotation_user_ids: input.rotation_user_ids,
            points: input.points,
            priority: input.priority,
        },
        tz_offset_minutes,
    )
    .await
    .map_err(|e| error::CreateItemSeriesError::from(to_msg(e)))?;
    Ok(output::CreateItemSeriesOutput { series_id })
}

pub async fn get_item_series(
    input: input::GetItemSeriesInput,
    server::Extension(projects): server::Extension<Arc<dyn ProjectRepo>>,
    server::Extension(teams): server::Extension<Arc<dyn TeamRepo>>,
    server::Extension(item_series): server::Extension<Arc<dyn ItemSeriesRepo>>,
    server::Extension(auth): server::Extension<AuthUser>,
) -> Result<output::GetItemSeriesOutput, error::GetItemSeriesError> {
    let series = item_series_service::get_series(
        &projects,
        &teams,
        &item_series,
        &auth.user_id,
        &input.series_id,
    )
    .await
    .map_err(|e| error::GetItemSeriesError::from(to_msg(e)))?;
    let rotation_user_ids = item_series
        .list_rotation_members(&series.id)
        .await
        .map_err(|e| error::GetItemSeriesError::from(to_msg(e.into())))?;
    Ok(output::GetItemSeriesOutput {
        series_id: series.id,
        project_id: series.project_id,
        name: series.name,
        description: series.description,
        event_type: series.event_type,
        recurrence: series.recurrence,
        anchor_date: SmithyDateTime::from_secs(series.anchor_date.timestamp()),
        item_type: to_sdk_item_type(series.item_type),
        basis: series.basis,
        assigned_to_user_id: series.assigned_to_user_id,
        rotation_user_ids: (!rotation_user_ids.is_empty()).then_some(rotation_user_ids),
        points: series.points,
        priority: series.priority,
    })
}

pub async fn update_item_series(
    input: input::UpdateItemSeriesInput,
    server::Extension(projects): server::Extension<Arc<dyn ProjectRepo>>,
    server::Extension(teams): server::Extension<Arc<dyn TeamRepo>>,
    server::Extension(item_series): server::Extension<Arc<dyn ItemSeriesRepo>>,
    server::Extension(users): server::Extension<Arc<dyn UserRepo>>,
    server::Extension(auth): server::Extension<AuthUser>,
) -> Result<output::UpdateItemSeriesOutput, error::UpdateItemSeriesError> {
    let tz_offset_minutes =
        request_tz_offset_minutes(input.timezone_offset_minutes, &users, &auth.user_id).await;
    item_series_service::update_series(
        &projects,
        &teams,
        &item_series,
        &auth.user_id,
        &input.series_id,
        UpdateItemSeriesParams {
            name: input.name,
            description: input.description,
            event_type: input.event_type,
            recurrence: input.recurrence,
            anchor_date: anchor_from_input(&input.anchor_date),
            item_type: to_domain_item_type(Some(input.item_type)).unwrap(),
            basis: input.basis,
            assigned_to_user_id: input.assigned_to_user_id,
            rotation_user_ids: input.rotation_user_ids,
            points: input.points,
            priority: input.priority,
        },
        tz_offset_minutes,
    )
    .await
    .map_err(|e| error::UpdateItemSeriesError::from(to_msg(e)))?;
    Ok(output::UpdateItemSeriesOutput {})
}

pub async fn delete_item_series(
    input: input::DeleteItemSeriesInput,
    server::Extension(projects): server::Extension<Arc<dyn ProjectRepo>>,
    server::Extension(teams): server::Extension<Arc<dyn TeamRepo>>,
    server::Extension(item_series): server::Extension<Arc<dyn ItemSeriesRepo>>,
    server::Extension(auth): server::Extension<AuthUser>,
) -> Result<output::DeleteItemSeriesOutput, error::DeleteItemSeriesError> {
    item_series_service::delete_series(
        &projects,
        &teams,
        &item_series,
        &auth.user_id,
        &input.series_id,
    )
    .await
    .map_err(|e| error::DeleteItemSeriesError::from(to_msg(e)))?;
    Ok(output::DeleteItemSeriesOutput {})
}

pub async fn list_item_series_for_project(
    input: input::ListItemSeriesForProjectInput,
    server::Extension(projects): server::Extension<Arc<dyn ProjectRepo>>,
    server::Extension(teams): server::Extension<Arc<dyn TeamRepo>>,
    server::Extension(item_series): server::Extension<Arc<dyn ItemSeriesRepo>>,
    server::Extension(auth): server::Extension<AuthUser>,
) -> Result<output::ListItemSeriesForProjectOutput, error::ListItemSeriesForProjectError> {
    let series_list = item_series_service::list_series_for_project(
        &projects,
        &teams,
        &item_series,
        &auth.user_id,
        &input.project_id,
    )
    .await
    .map_err(|e| error::ListItemSeriesForProjectError::from(to_msg(e)))?;
    let mut series = Vec::with_capacity(series_list.len());
    for s in series_list {
        let rotation_user_ids = item_series
            .list_rotation_members(&s.id)
            .await
            .map_err(|e| error::ListItemSeriesForProjectError::from(to_msg(e.into())))?;
        series.push(to_summary(s, rotation_user_ids));
    }
    Ok(output::ListItemSeriesForProjectOutput { series })
}

/// `sort_order` deliberately doesn't cross the wire — it's an append counter the service
/// maintains, not an authored field, and `list_series_children` already returns definitions in
/// it (see `ItemSeriesChildSummary` in item_series.smithy).
fn to_child_summary(child: ItemSeriesChild) -> model::ItemSeriesChildSummary {
    model::ItemSeriesChildSummary {
        child_id: child.id,
        series_id: child.series_id,
        name: child.name,
        description: child.description,
        days_before: child.days_before,
        priority: child.priority,
    }
}

pub async fn list_item_series_children(
    input: input::ListItemSeriesChildrenInput,
    server::Extension(projects): server::Extension<Arc<dyn ProjectRepo>>,
    server::Extension(teams): server::Extension<Arc<dyn TeamRepo>>,
    server::Extension(item_series): server::Extension<Arc<dyn ItemSeriesRepo>>,
    server::Extension(auth): server::Extension<AuthUser>,
) -> Result<output::ListItemSeriesChildrenOutput, error::ListItemSeriesChildrenError> {
    let children = item_series_service::list_series_children(
        &projects,
        &teams,
        &item_series,
        &auth.user_id,
        &input.series_id,
    )
    .await
    .map_err(|e| error::ListItemSeriesChildrenError::from(to_msg(e)))?;
    Ok(output::ListItemSeriesChildrenOutput {
        children: children.into_iter().map(to_child_summary).collect(),
    })
}

pub async fn create_item_series_child(
    input: input::CreateItemSeriesChildInput,
    server::Extension(projects): server::Extension<Arc<dyn ProjectRepo>>,
    server::Extension(teams): server::Extension<Arc<dyn TeamRepo>>,
    server::Extension(item_series): server::Extension<Arc<dyn ItemSeriesRepo>>,
    server::Extension(auth): server::Extension<AuthUser>,
) -> Result<output::CreateItemSeriesChildOutput, error::CreateItemSeriesChildError> {
    let child_id = item_series_service::create_series_child(
        &projects,
        &teams,
        &item_series,
        &auth.user_id,
        &input.series_id,
        SeriesChildParams {
            name: input.name,
            description: input.description,
            days_before: input.days_before,
            priority: input.priority,
        },
    )
    .await
    .map_err(|e| error::CreateItemSeriesChildError::from(to_msg(e)))?;
    Ok(output::CreateItemSeriesChildOutput { child_id })
}

pub async fn update_item_series_child(
    input: input::UpdateItemSeriesChildInput,
    server::Extension(projects): server::Extension<Arc<dyn ProjectRepo>>,
    server::Extension(teams): server::Extension<Arc<dyn TeamRepo>>,
    server::Extension(item_series): server::Extension<Arc<dyn ItemSeriesRepo>>,
    server::Extension(auth): server::Extension<AuthUser>,
) -> Result<output::UpdateItemSeriesChildOutput, error::UpdateItemSeriesChildError> {
    item_series_service::update_series_child(
        &projects,
        &teams,
        &item_series,
        &auth.user_id,
        &input.series_id,
        &input.child_id,
        SeriesChildParams {
            name: input.name,
            description: input.description,
            days_before: input.days_before,
            priority: input.priority,
        },
    )
    .await
    .map_err(|e| error::UpdateItemSeriesChildError::from(to_msg(e)))?;
    Ok(output::UpdateItemSeriesChildOutput {})
}

pub async fn delete_item_series_child(
    input: input::DeleteItemSeriesChildInput,
    server::Extension(projects): server::Extension<Arc<dyn ProjectRepo>>,
    server::Extension(teams): server::Extension<Arc<dyn TeamRepo>>,
    server::Extension(item_series): server::Extension<Arc<dyn ItemSeriesRepo>>,
    server::Extension(auth): server::Extension<AuthUser>,
) -> Result<output::DeleteItemSeriesChildOutput, error::DeleteItemSeriesChildError> {
    item_series_service::delete_series_child(
        &projects,
        &teams,
        &item_series,
        &auth.user_id,
        &input.series_id,
        &input.child_id,
    )
    .await
    .map_err(|e| error::DeleteItemSeriesChildError::from(to_msg(e)))?;
    Ok(output::DeleteItemSeriesChildOutput {})
}
