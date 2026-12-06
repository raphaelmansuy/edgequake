//! SPEC-021 P-G9 — query result cache invalidation wiring.

use std::sync::Arc;

use edgequake_api::AppState;
use edgequake_query::engine::QueryRequest;
use edgequake_query::QueryMode;

#[tokio::test]
async fn spec021_query_cache_invalidates_on_engine_bump() {
    let state = AppState::test_state();
    let engine = Arc::clone(&state.query.engine_impl);
    let cache = engine
        .result_cache()
        .expect("production engine has result cache");

    let mut req = QueryRequest::new("repeatable context query");
    req.context_only = true;
    req.mode = Some(QueryMode::Hybrid);

    engine.query(req.clone()).await.expect("first query");
    assert_eq!(cache.misses(), 1);

    engine.query(req.clone()).await.expect("cached query");
    assert_eq!(cache.hits(), 1);

    engine.invalidate_result_cache();

    engine.query(req).await.expect("post-invalidation query");
    assert_eq!(
        cache.misses(),
        2,
        "invalidate_result_cache must force a retrieval miss"
    );
}

#[test]
fn spec021_test_state_builds_engine_with_result_cache() {
    let state = AppState::test_state();
    assert!(
        state.query.engine_impl.result_cache().is_some(),
        "test_state must mirror production query bootstrap (embedding + result cache)"
    );
}

/// Deleting a document must invalidate the query result cache, otherwise
/// `context_only` queries keep returning the deleted document's sources.
#[tokio::test]
async fn spec021_document_deletion_invalidates_query_result_cache() {
    use edgequake_tasks::DeletionTaskData;

    let state = AppState::test_state();
    let engine = Arc::clone(&state.query.engine_impl);
    let cache = engine
        .result_cache()
        .expect("production engine has result cache");
    let ws = "00000000-0000-0000-0000-0000000000cd";

    let mut req = QueryRequest::new("query cached before delete").with_workspace_id(ws);
    req.context_only = true;
    req.mode = Some(QueryMode::Hybrid);

    engine.query(req.clone()).await.expect("first query");
    engine.query(req.clone()).await.expect("cached query");
    assert_eq!(cache.hits(), 1, "second identical query must hit the cache");
    let misses_before = cache.misses();

    let data = DeletionTaskData {
        document_id: "cache-doc".to_string(),
        key_prefix: "cache-doc".to_string(),
        workspace_id: ws.to_string(),
        tenant_id: "default".to_string(),
        deletion_track_id: "track-cache".to_string(),
        metadata_key: None,
        chunk_ids: Vec::new(),
        has_content: false,
        content_hash: None,
        pdf_id: None,
        ingest_track_id: None,
        document_status: None,
    };
    let tenant = edgequake_api::TenantContext {
        tenant_id: Some("default".to_string()),
        workspace_id: Some(ws.to_string()),
        user_id: None,
    };
    edgequake_api::services::perform_document_deletion(&state, &data, &tenant)
        .await
        .expect("perform_document_deletion");

    engine.query(req).await.expect("post-delete query");
    assert_eq!(
        cache.misses(),
        misses_before + 1,
        "document deletion must invalidate the workspace query result cache"
    );
}
