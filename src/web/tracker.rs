//! Tracker contract routes (#94). Operator-authenticated; all work is
//! in `Store` (store/tracker.rs) on top of the #93 board checks.
use super::automation::body;
use super::*;

pub(super) fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/connections/{id}/board/fields", get(board_fields))
        .route("/api/connections/{id}/board/result-field", post(set_result_field))
        .route(
            "/api/tasks/{id}/tracker",
            get(get_tracker).post(link_tracker).delete(unlink_tracker),
        )
        .route("/api/tasks/{id}/tracker/sync", post(sync_tracker))
        .route("/api/tasks/{id}/tracker/retry", post(retry_tracker))
}

async fn board_fields(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || Ok(Json(json!({"fields": app.store.tracker_board_fields(&id)?})))).await
}

async fn set_result_field(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["field_id"])?;
    let field_id = req_str(&input, "field_id")?.to_owned();
    blocking(move || Ok(Json(json!({"result_field": app.store.tracker_set_result_field(&id, &field_id, "operator")?})))).await
}

async fn get_tracker(State(app): State<Shared>, h: HeaderMap, Path(id): Path<i64>) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || Ok(Json(json!({"tracker": app.store.tracker_json(id)?})))).await
}

async fn link_tracker(State(app): State<Shared>, h: HeaderMap, Path(id): Path<i64>, bytes: Bytes) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["connection_id", "item_id"])?;
    let connection_id = req_str(&input, "connection_id")?.to_owned();
    let item_id = req_str(&input, "item_id")?.to_owned();
    blocking(move || Ok(Json(json!({"tracker": app.store.tracker_link_task(id, &connection_id, &item_id, "operator")?})))).await
}

async fn unlink_tracker(State(app): State<Shared>, h: HeaderMap, Path(id): Path<i64>) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        app.store.tracker_unlink_task(id, "operator")?;
        Ok(Json(json!({"tracker": app.store.tracker_json(id)?})))
    })
    .await
}

async fn sync_tracker(State(app): State<Shared>, h: HeaderMap, Path(id): Path<i64>) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || Ok(Json(json!({"tracker": app.store.tracker_sync_task(id)?})))).await
}

async fn retry_tracker(State(app): State<Shared>, h: HeaderMap, Path(id): Path<i64>) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || Ok(Json(json!({"tracker": app.store.tracker_retry_task(id, "operator")?})))).await
}
