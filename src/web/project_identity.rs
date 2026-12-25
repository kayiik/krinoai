//! Operator routes for durable Project identity and its workspace links.
use super::automation::body;
use super::*;

pub(super) fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/project-identities", get(list).post(create))
        .route("/api/project-identities/{id}", get(detail).post(update))
        .route("/api/project-identities/{id}/links", post(link))
        .route("/api/project-identities/{id}/workspace", post(workspace))
        .route("/api/project-identities/{id}/links/{link}", axum::routing::delete(unlink))
}

async fn list(State(app): State<Shared>, h: HeaderMap) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || Ok(Json(json!({"projects": app.store.project_identities()?})))).await
}

async fn detail(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || Ok(Json(json!({"project": app.store.project_identity(&id)?})))).await
}

async fn create(State(app): State<Shared>, h: HeaderMap, bytes: Bytes) -> ApiResult {
    let actor = operator(&app, &h)?;
    let b = body(&bytes, &["name", "objective"])?;
    blocking(move || {
        let project = app.store.create_project_identity(req_str(&b, "name")?, b["objective"].as_str().unwrap_or(""), &actor)?;
        Ok(Json(json!({"project": project})))
    })
    .await
}

async fn update(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> ApiResult {
    let actor = operator(&app, &h)?;
    let b = body(&bytes, &["name", "objective"])?;
    blocking(move || {
        let project = app.store.update_project_identity(&id, b["name"].as_str(), b["objective"].as_str(), &actor)?;
        Ok(Json(json!({"project": project})))
    })
    .await
}

async fn link(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> ApiResult {
    let actor = operator(&app, &h)?;
    let b = body(&bytes, &["kind", "workspace_id", "target"])?;
    blocking(move || {
        let project = app.store.link_project_identity(&id, req_str(&b, "kind")?, b["workspace_id"].as_i64(), b["target"].as_str(), &actor)?;
        Ok(Json(json!({"project": project})))
    })
    .await
}

async fn unlink(State(app): State<Shared>, h: HeaderMap, Path((id, link)): Path<(String, String)>) -> ApiResult {
    let actor = operator(&app, &h)?;
    blocking(move || Ok(Json(json!({"project": app.store.unlink_project_identity(&id, &link, &actor)?})))).await
}

/// Give a folder-less project its private managed workspace (idempotent).
async fn workspace(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> ApiResult {
    let actor = operator(&app, &h)?;
    blocking(move || {
        let workspace_id = app.store.ensure_project_workspace(&id, &actor)?;
        Ok(Json(json!({"workspace_id": workspace_id, "project": app.store.project_identity(&id)?})))
    })
    .await
}
