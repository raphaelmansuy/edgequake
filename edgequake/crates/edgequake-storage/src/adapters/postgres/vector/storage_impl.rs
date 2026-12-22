use async_trait::async_trait;
use sqlx::Row;

use super::super::ann_exact_reorder_policy::{build_ann_select_sql, AnnExactReorderPolicy};

/// Vectors for one batch of chunk ids (MMR).
///
/// `$1` is the legacy keys, `$2` is the chunk UUIDs. Each id is looked up on
/// `chunks.legacy_chunk_key` or `chunks_pkey`. `OFFSET 0` keeps that lookup
/// from being rewritten into a scan. Equality on `legacy_chunk_key` is
/// leakproof, so forced row security can use `idx_chunks_tenant_legacy_key`.
/// `metadata->>'legacy_chunk_key'` is not, and must not appear here.
///
/// The widest stored row wins when several models exist. The dimension is
/// whatever was written — this statement does not assume `halfvec(1536)`.
const EMBEDDINGS_BY_IDS_SQL: &str = r#"
    SELECT DISTINCT ON (requested_id)
           requested_id,
           embedding
    FROM (
        SELECT wanted.key AS requested_id,
               ce.embedding::text AS embedding,
               ce.dimensions,
               ce.model_id
        FROM unnest($1::text[]) AS wanted(key)
        JOIN LATERAL (
            SELECT c.id
            FROM chunks c
            WHERE c.legacy_chunk_key = wanted.key
            OFFSET 0
        ) c ON true
        JOIN chunk_embeddings ce ON ce.chunk_id = c.id
        UNION ALL
        SELECT wanted.id::text AS requested_id,
               ce.embedding::text AS embedding,
               ce.dimensions,
               ce.model_id
        FROM unnest($2::uuid[]) AS wanted(id)
        JOIN LATERAL (
            SELECT c.id
            FROM chunks c
            WHERE c.id = wanted.id
            OFFSET 0
        ) c ON true
        JOIN chunk_embeddings ce ON ce.chunk_id = c.id
    ) hits
    ORDER BY requested_id, dimensions DESC, model_id
"#;
use super::super::statement_timeout::{vector_query_statement_timeout_ms, LocalTimeoutTx};
use super::PgVectorStorage;
use crate::error::{Result, StorageError};
use crate::traits::{MetadataFilter, VectorSearchResult, VectorStorage};

#[async_trait]
impl VectorStorage for PgVectorStorage {
    fn namespace(&self) -> &str {
        &self.namespace
    }

    fn dimension(&self) -> usize {
        self.dimension
    }

    fn is_typed_authority(&self) -> bool {
        crate::vector_backend::vector_backend_reads_typed(crate::vector_backend_from_env())
    }

    async fn initialize(&self) -> Result<()> {
        self.pool.initialize().await?;
        // SPEC-091: typed backend is write authority — do not CREATE legacy
        // `eq_*_vectors` (LD-03 / write-stop). Legacy rollback still creates.
        if crate::legacy_vector_writes_stopped() {
            tracing::debug!(
                table = %self.table_name,
                "SPEC-091: typed vector backend — skipping runtime create_table (write-stop)"
            );
            return Ok(());
        }
        // SPEC-091 W4 (LD-03): once the chunk fleet is retired under legacy
        // rollback edge cases, do not recreate chunk-dedicated tables.
        if self.legacy_chunk_ddl_retired().await {
            tracing::debug!(
                table = %self.table_name,
                "SPEC-091 W4/IW2: legacy vector table retired — skipping runtime create_table (LD-03)"
            );
            return Ok(());
        }
        self.create_table().await?;
        Ok(())
    }

    async fn finalize(&self) -> Result<()> {
        Ok(())
    }

    /**
     * @dataop      DATA-PGVEC-VECTORS-ANN-QUERY-001
     * @engine      pgvector 0.8.x
     * @intent      Top-K approximate nearest-neighbour search (unfiltered), optional id prefilter.
     * @tables      eq_{ns}_vectors(embedding vector|halfvec, id, metadata)
     * @indexes     HNSW/IVFFlat on embedding (vector_cosine_ops); PK(id)
     * @complexity  time: O(ef_search * log N) expected ANN; space: O(K + ef_search); io: ~ef_search pages
     * @limits      - K clamped by caller; ef_search = clamp(4*K, 40, 1000)
     *              - Unfiltered: iterative_scan not set (post-filter N/A)
     *              - Index must fit shared_buffers for stated latency; seq-scan cliff if ANN missing
     * @scaling     See docs/data-layer/benchmarks/001.md
     * @tests       tests/data_layer/data_layer_limits.rs (PG16/17/18)
     * @pgversions  16: ok | 17: ok | 18: ok
     * @docs        specs/088-data-layer/pgvector.md#data-pgvec-vectors-ann-query-001
     */
    async fn query(
        &self,
        query_embedding: &[f32],
        top_k: usize,
        filter_ids: Option<&[String]>,
    ) -> Result<Vec<VectorSearchResult>> {
        let _timer =
            crate::TimedStorageOp::start_dataop(crate::dataop::DATA_PGVEC_VECTORS_ANN_QUERY_001);
        self.validate_query_dimension(query_embedding)?;
        // #405 sibling: typed dense ANN is workspace-scoped via query_filtered.
        // Unfiltered query cannot express a workspace — never SELECT retired eq_*_vectors.
        if crate::vector_backend::vector_backend_reads_typed(crate::vector_backend_from_env()) {
            tracing::debug!(
                table = %self.table_name,
                "SPEC-091/#405: typed backend — unfiltered query returns empty (use query_filtered with workspace)"
            );
            let _ = (query_embedding, top_k, filter_ids);
            return Ok(Vec::new());
        }
        if self.skip_legacy_read_if_absent("query").await? {
            return Ok(Vec::new());
        }
        let pool = self.pool.get().await?;
        let embedding_str = Self::format_embedding(query_embedding);
        let emb_type = self.embedding_pg_type();
        // SPEC-090 F-090-06: couple exact reorder when iterative_scan is relaxed_order.
        let reorder = AnnExactReorderPolicy::for_search(
            super::super::HnswRuntimePolicy::from_env().iterative_scan_mode,
            top_k,
        );
        // When reorder is on, tune ef_search against the wider candidate pool.
        let tune_k = reorder.effective_candidate_k(top_k);

        let sql = if let Some(ids) = filter_ids {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            crate::dataop::sql_comment(
                crate::dataop::DATA_PGVEC_VECTORS_ANN_QUERY_001,
                &build_ann_select_sql(
                    &self.table_name,
                    emb_type,
                    "WHERE id = ANY($2)",
                    3,
                    top_k,
                    &reorder,
                ),
            )
        } else {
            crate::dataop::sql_comment(
                crate::dataop::DATA_PGVEC_VECTORS_ANN_QUERY_001,
                &build_ann_select_sql(&self.table_name, emb_type, "", 2, top_k, &reorder),
            )
        };

        // QW3: run inside a short transaction so we can raise recall via
        // `SET LOCAL` GUCs scoped to just this search (never leaking onto the
        // shared pooled connection). SPEC-090 F-090-27: also SET LOCAL
        // statement_timeout so Postgres cancels before the app abandons the future.
        let mut conn = pool.acquire().await.map_err(|e| {
            StorageError::Connection(format!("Failed to acquire connection for query: {e}"))
        })?;
        let timeout_ms = vector_query_statement_timeout_ms();
        let mut timed = LocalTimeoutTx::begin(&mut conn, timeout_ms).await?;

        for stmt in
            Self::search_tuning_statements(self.effective_index_type(), tune_k, false, false)
        {
            sqlx::query(&stmt)
                .execute(timed.as_mut())
                .await
                .map_err(|e| StorageError::Database(format!("Failed to set search GUC: {}", e)))?;
        }

        let rows = if let Some(ids) = filter_ids {
            sqlx::query(&sql)
                .bind(&embedding_str)
                .bind(ids)
                .bind(top_k as i32)
                .fetch_all(timed.as_mut())
                .await
        } else {
            sqlx::query(&sql)
                .bind(&embedding_str)
                .bind(top_k as i32)
                .fetch_all(timed.as_mut())
                .await
        };

        let rows =
            rows.map_err(|e| StorageError::Database(format!("Vector query failed: {}", e)))?;

        timed
            .commit()
            .await
            .map_err(|e| StorageError::Database(format!("Failed to commit query tx: {}", e)))?;

        let results: Vec<VectorSearchResult> = rows
            .iter()
            .map(|row| {
                let id: String = row.get("id");
                let score: f64 = row.get("score");
                let metadata: serde_json::Value = row.get("metadata");
                VectorSearchResult {
                    id,
                    score: score as f32,
                    metadata,
                }
            })
            .collect();

        // SPEC-091 IP2: serving fence (default on; explicit off disables).
        let results =
            super::super::serving_fence_query::apply_serving_fence(&pool, results).await?;

        Ok(results)
    }

    async fn upsert(&self, data: &[(String, Vec<f32>, serde_json::Value)]) -> Result<()> {
        self.upsert_report_created(data).await.map(|_| ())
    }

    // @dataop      DATA-PGVEC-VECTORS-UPSERT-BATCH-004
    // @engine      pgvector 0.8.x (secondary: postgres)
    // @intent      Batch upsert embeddings via UNNEST + ON CONFLICT; report newly inserted IDs.
    // @tables      eq_{ns}_vectors
    // @indexes     PK(id); HNSW graph insert cost on new rows
    // @complexity  time: O(B log N) per batch B<=1000; space: O(B * D)
    // @limits      - Batch chunk <=1000; dim must match table; duplicate IDs last-write-wins
    //              - HNSW insert under concurrent load may bloat; no long txn across network
    // @scaling     Linear in B; index build separate (DDL)
    // @tests       tests/data_layer/data_layer_limits.rs
    // @pgversions  16: ok | 17: ok | 18: ok
    // @docs        specs/088-data-layer/pgvector.md#data-pgvec-vectors-upsert-batch-004
    /// SPEC-059: `RETURNING (xmax = 0) AS inserted` — atomic insert detection.
    async fn upsert_report_created(
        &self,
        data: &[(String, Vec<f32>, serde_json::Value)],
    ) -> Result<Vec<String>> {
        let _timer =
            crate::TimedStorageOp::start_dataop(crate::dataop::DATA_PGVEC_VECTORS_UPSERT_BATCH_004);
        if data.is_empty() {
            return Ok(Vec::new());
        }

        // SPEC-091: typed backend write-stop — do not INSERT into legacy
        // `eq_*_vectors`. Typed `chunk_embeddings` / fleet tables are SSOT;
        // callers dual-write those paths separately (fail-closed).
        if crate::legacy_vector_writes_stopped() {
            tracing::debug!(
                table = %self.table_name,
                rows = data.len(),
                "SPEC-091: typed vector backend — legacy upsert write-stop (no-op)"
            );
            return Ok(Vec::new());
        }

        // QW2 edge case #1: validate EVERY embedding dimension up front (fail
        // fast, all-or-nothing). WHY: a single malformed row must not be
        // silently committed alongside good rows, and validating before we
        // build the batch arrays avoids partial writes.
        for (id, embedding, _) in data {
            if embedding.len() != self.dimension {
                return Err(StorageError::InvalidQuery(format!(
                    "Embedding dimension mismatch for id '{}': expected {}, got {}",
                    id,
                    self.dimension,
                    embedding.len()
                )));
            }
        }

        // QW2 edge case #2: de-duplicate IDs WITHIN the batch (last-write-wins).
        // WHY: `INSERT ... SELECT ... ON CONFLICT DO UPDATE` raises
        // "ON CONFLICT DO UPDATE command cannot affect row a second time" if the
        // same conflict target appears twice in one statement. We keep only the
        // last occurrence of each id, matching the previous row-by-row loop's
        // observable behavior (later rows overwrote earlier ones).
        let mut last_index: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::with_capacity(data.len());
        for (i, (id, _, _)) in data.iter().enumerate() {
            last_index.insert(id.as_str(), i);
        }
        let kept: Vec<usize> = (0..data.len())
            .filter(|&i| last_index.get(data[i].0.as_str()) == Some(&i))
            .collect();

        let pool = self.pool.get().await?;

        // QW2: single round trip per chunk via UNNEST instead of one INSERT per
        // row. WHY chunk: bounds per-statement memory/transaction size for very
        // large ingests; UNNEST keeps the bind-parameter count constant (4)
        // regardless of row count, so we are not limited by Postgres' 65535
        // parameter cap.
        // SPEC-090 F-090-02 / LAW-P3: commit **per chunk** (idempotent ON CONFLICT);
        // document-scoped TX pinned xmin and blocked vacuum for the whole ingest.
        // SPEC-047 P3: tunable via EDGEQUAKE_VECTOR_UPSERT_CHUNK (default 1000).
        let chunk_size = crate::vector_upsert_chunk_size();

        let emb_type = self.embedding_pg_type();
        // SPEC-090 F-090-03: resolve content in-app (4th UNNEST) — no correlated KV subquery.
        let join_kv = self.chunk_kv_table_exists_cached().await.unwrap_or(false);
        let emb_model = crate::embedding_model_key_from_env();
        // SPEC-059: xmax=0 means freshly inserted; non-zero means ON CONFLICT update.
        // SPEC-090 F-090-23: stamp embedding identity columns + metadata keys.
        let sql = format!(
            r#"
            INSERT INTO {table} (
                id, embedding, metadata, document_id, tenant_id, workspace_id,
                content_tsv, embedding_model, embedding_dim, embedding_norm
            )
            SELECT
                t.id,
                t.embedding::{emb_type},
                t.metadata
                  || jsonb_build_object(
                       'embedding_model', COALESCE(t.metadata->>'embedding_model', $5::text),
                       'embedding_dim', {dim},
                       'embedding_norm', 'cosine'
                     ),
                COALESCE(t.metadata->>'document_id', t.metadata->>'source_document_id'),
                t.metadata->>'tenant_id',
                t.metadata->>'workspace_id',
                to_tsvector('english', coalesce(t.content, '')),
                COALESCE(t.metadata->>'embedding_model', $5::text),
                {dim},
                'cosine'
            FROM UNNEST($1::text[], $2::text[], $3::jsonb[], $4::text[]) AS t(id, embedding, metadata, content)
            ON CONFLICT (id) DO UPDATE SET
                embedding = EXCLUDED.embedding,
                metadata = EXCLUDED.metadata,
                document_id = EXCLUDED.document_id,
                tenant_id = EXCLUDED.tenant_id,
                workspace_id = EXCLUDED.workspace_id,
                content_tsv = EXCLUDED.content_tsv,
                embedding_model = EXCLUDED.embedding_model,
                embedding_dim = EXCLUDED.embedding_dim,
                embedding_norm = EXCLUDED.embedding_norm
            RETURNING id, (xmax = 0) AS inserted
            "#,
            table = self.table_name,
            emb_type = emb_type,
            dim = self.dimension
        );

        let mut created: Vec<String> = Vec::new();
        for chunk in kept.chunks(chunk_size) {
            let mut ids: Vec<String> = Vec::with_capacity(chunk.len());
            let mut embeddings: Vec<String> = Vec::with_capacity(chunk.len());
            let mut metadatas: Vec<serde_json::Value> = Vec::with_capacity(chunk.len());
            let mut contents: Vec<String> = Vec::with_capacity(chunk.len());
            let mut missing_keys: Vec<String> = Vec::new();
            let mut missing_idx: Vec<usize> = Vec::new();
            for &i in chunk {
                let (id, embedding, metadata) = &data[i];
                ids.push(id.clone());
                embeddings.push(Self::format_embedding(embedding));
                metadatas.push(metadata.clone());
                if let Some(c) = metadata.get("content").and_then(|v| v.as_str()) {
                    contents.push(c.to_string());
                } else {
                    let ref_key = metadata
                        .get("content_ref")
                        .and_then(|v| v.as_str())
                        .unwrap_or(id.as_str())
                        .to_string();
                    missing_keys.push(ref_key);
                    missing_idx.push(contents.len());
                    contents.push(String::new());
                }
            }
            if join_kv && !missing_keys.is_empty() {
                let kv_sql = format!(
                    "SELECT key, value->>'content' AS content FROM {} WHERE key = ANY($1)",
                    self.chunk_kv_table_name
                );
                let rows = sqlx::query(&kv_sql)
                    .bind(&missing_keys)
                    .fetch_all(&pool)
                    .await
                    .map_err(|e| {
                        StorageError::Database(format!("KV content resolve failed: {e}"))
                    })?;
                let mut map = std::collections::HashMap::new();
                for row in rows {
                    let k: String = row.get("key");
                    let c: Option<String> = row.get("content");
                    if let Some(c) = c {
                        map.insert(k, c);
                    }
                }
                for (pos, key) in missing_keys.iter().enumerate() {
                    if let Some(c) = map.get(key) {
                        contents[missing_idx[pos]] = c.clone();
                    }
                }
            }

            let mut tx = pool.begin().await.map_err(|e| {
                StorageError::Database(format!("Failed to begin upsert chunk tx: {}", e))
            })?;
            let rows = sqlx::query(&sql)
                .bind(&ids)
                .bind(&embeddings)
                .bind(&metadatas)
                .bind(&contents)
                .bind(&emb_model)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| StorageError::Database(format!("Batch upsert failed: {}", e)))?;
            tx.commit().await.map_err(|e| {
                StorageError::Database(format!("Failed to commit upsert chunk tx: {}", e))
            })?;
            for row in rows {
                let id: String = row.get("id");
                let inserted: bool = row.get("inserted");
                if inserted {
                    created.push(id);
                }
            }
        }

        Ok(created)
    }

    async fn delete(&self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }

        // SPEC-383: skip SQL when the legacy relation is gone (no 42P01 noise).
        // SPEC-111: still DELETE residual rows when the table exists.
        if self.skip_legacy_mutate_if_absent("Delete").await? {
            return Ok(());
        }
        let pool = self.pool.get().await?;

        let sql = format!("DELETE FROM {} WHERE id = ANY($1)", self.table_name);

        match sqlx::query(&sql).bind(ids).execute(&pool).await {
            Ok(_) => Ok(()),
            Err(e) => Self::map_legacy_mutate_err(e, "Delete", &self.table_name),
        }
    }

    async fn delete_entity(&self, entity_name: &str) -> Result<()> {
        if self.skip_legacy_mutate_if_absent("Delete entity").await? {
            return Ok(());
        }
        let pool = self.pool.get().await?;

        let sql = format!(
            "DELETE FROM {} WHERE metadata->>'entity_name' = $1",
            self.table_name
        );

        match sqlx::query(&sql).bind(entity_name).execute(&pool).await {
            Ok(_) => Ok(()),
            Err(e) => Self::map_legacy_mutate_err(e, "Delete entity", &self.table_name),
        }
    }

    async fn delete_entities_batch(&self, entity_names: &[String]) -> Result<usize> {
        if entity_names.is_empty() {
            return Ok(0);
        }
        let mut unique = entity_names.to_vec();
        unique.sort();
        unique.dedup();
        if self
            .skip_legacy_mutate_if_absent("Batch delete entities")
            .await?
        {
            return Ok(0);
        }
        let pool = self.pool.get().await?;
        let sql = format!(
            "DELETE FROM {} WHERE metadata->>'entity_name' = ANY($1::text[])",
            self.table_name
        );
        match sqlx::query(&sql).bind(&unique).execute(&pool).await {
            Ok(_) => Ok(unique.len()),
            Err(e) => {
                Self::map_legacy_mutate_err(e, "Batch delete entities", &self.table_name)?;
                Ok(0)
            }
        }
    }

    async fn delete_entity_relations(&self, entity_name: &str) -> Result<()> {
        if self
            .skip_legacy_mutate_if_absent("Delete entity relations")
            .await?
        {
            return Ok(());
        }
        let pool = self.pool.get().await?;
        // SPEC-090 F-090-09b: UNION ctid arms — avoid non-sargable OR across JSONB keys.
        let sql = format!(
            r#"
            DELETE FROM {table}
            WHERE ctid IN (
                SELECT ctid FROM {table} WHERE metadata->>'source' = $1
                UNION
                SELECT ctid FROM {table} WHERE metadata->>'target' = $1
            )
            "#,
            table = self.table_name
        );

        match sqlx::query(&sql).bind(entity_name).execute(&pool).await {
            Ok(_) => Ok(()),
            Err(e) => Self::map_legacy_mutate_err(e, "Delete entity relations", &self.table_name),
        }
    }

    async fn get_by_id(&self, id: &str) -> Result<Option<Vec<f32>>> {
        if self.skip_legacy_read_if_absent("get_by_id").await? {
            return Ok(None);
        }
        let pool = self.pool.get().await?;

        let sql = format!(
            "SELECT embedding::text FROM {} WHERE id = $1",
            self.table_name
        );

        let row: Option<(String,)> = sqlx::query_as(&sql)
            .bind(id)
            .fetch_optional(&pool)
            .await
            .map_err(|e| StorageError::Database(format!("Get by ID failed: {}", e)))?;

        Ok(row.map(|(embedding_str,)| Self::parse_embedding(&embedding_str)))
    }

    async fn get_by_ids(&self, ids: &[String]) -> Result<Vec<(String, Vec<f32>)>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if self.skip_legacy_read_if_absent("get_by_ids").await? {
            return Ok(Vec::new());
        }

        let pool = self.pool.get().await?;

        let sql = format!(
            "SELECT id, embedding::text FROM {} WHERE id = ANY($1)",
            self.table_name
        );

        let rows: Vec<(String, String)> = sqlx::query_as(&sql)
            .bind(ids)
            .fetch_all(&pool)
            .await
            .map_err(|e| StorageError::Database(format!("Get by IDs failed: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|(id, embedding_str)| (id, Self::parse_embedding(&embedding_str)))
            .collect())
    }

    async fn get_embeddings_by_ids(&self, ids: &[String]) -> Result<Vec<(String, Vec<f32>)>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // Legacy rollback still stores chunk vectors in `eq_*_vectors`.
        if !self.is_typed_authority() {
            return self.get_by_ids(ids).await;
        }
        let pool = self.pool.get().await?;
        let mut keys = Vec::new();
        let mut uuids = Vec::new();
        for id in ids {
            if let Ok(parsed) = uuid::Uuid::parse_str(id) {
                uuids.push(parsed);
            } else {
                keys.push(id.clone());
            }
        }
        let rows: Vec<(String, String)> = sqlx::query_as(EMBEDDINGS_BY_IDS_SQL)
            .bind(&keys)
            .bind(&uuids)
            .fetch_all(&pool)
            .await
            .map_err(|e| StorageError::Database(format!("get_embeddings_by_ids failed: {e}")))?;
        Ok(rows
            .into_iter()
            .map(|(id, embedding_str)| (id, Self::parse_embedding(&embedding_str)))
            .collect())
    }

    async fn is_empty(&self) -> Result<bool> {
        if self.skip_legacy_read_if_absent("is_empty").await? {
            return Ok(true);
        }
        let pool = self.pool.get().await?;

        let sql = format!(
            "SELECT NOT EXISTS (SELECT 1 FROM {} LIMIT 1) AS is_empty",
            self.table_name
        );

        let row: (bool,) = sqlx::query_as(&sql)
            .fetch_one(&pool)
            .await
            .map_err(|e| StorageError::Database(format!("is_empty failed: {}", e)))?;

        Ok(row.0)
    }

    async fn count(&self) -> Result<usize> {
        if self.skip_legacy_read_if_absent("count").await? {
            return Ok(0);
        }

        let pool = self.pool.get().await?;

        // SPEC-011 iter 02 Fix A: O(1) read from maintained counter — never
        // `SELECT COUNT(*) FROM vectors`. Fallback to raw COUNT only if the
        // stats table is somehow absent (defensive, should not happen after init).
        let sql = format!(
            "SELECT row_count FROM {} WHERE id = 1",
            self.stats_table_name
        );

        let row: Option<(i64,)> = sqlx::query_as(&sql)
            .fetch_optional(&pool)
            .await
            .map_err(|e| StorageError::Database(format!("Vector count failed: {}", e)))?;

        if let Some((count,)) = row {
            return Ok(count as usize);
        }

        // SPEC-012 Fix H (self-heal): bootstrap stats on first hit if missing
        // (handles deployments that predate SPEC-011 iter 02).
        tracing::warn!(
            stats_table = %self.stats_table_name,
            "Vector stats row missing — running self-heal"
        );
        if let Err(e) = self.ensure_row_count_stats(&pool).await {
            tracing::warn!(error = %e, "Vector stats self-heal failed; falling back to COUNT(*)");
        }

        let fallback = format!("SELECT COUNT(*) FROM {}", self.table_name);
        let row: (i64,) = sqlx::query_as(&fallback)
            .fetch_one(&pool)
            .await
            .map_err(|e| StorageError::Database(format!("Vector count fallback failed: {}", e)))?;
        Ok(row.0 as usize)
    }

    async fn ping(&self) -> Result<()> {
        let pool = self.pool.get().await?;

        // SPEC-091: typed backend is SSOT — legacy `eq_*_vectors` may already be
        // dropped (migration 131) or never created for the default namespace.
        // Health must probe the typed table, not a retired fleet relation.
        let sql = if crate::legacy_vector_writes_stopped() {
            "SELECT 1 FROM chunk_embeddings LIMIT 1".to_string()
        } else if self.skip_legacy_read_if_absent("ping").await? {
            return Ok(());
        } else {
            format!("SELECT 1 FROM {} LIMIT 1", self.table_name)
        };

        sqlx::query(&sql)
            .fetch_optional(&pool)
            .await
            .map_err(|e| StorageError::Database(format!("Vector ping failed: {}", e)))?;

        Ok(())
    }

    async fn clear(&self) -> Result<()> {
        if self.skip_legacy_mutate_if_absent("Clear").await? {
            return Ok(());
        }
        let pool = self.pool.get().await?;

        let sql = format!("DELETE FROM {}", self.table_name);

        match sqlx::query(&sql).execute(&pool).await {
            Ok(_) => Ok(()),
            Err(e) => Self::map_legacy_mutate_err(e, "Clear", &self.table_name),
        }
    }

    /// Clear vectors for a specific workspace.
    ///
    /// QW6 / SPEC-090 F-090-09: sargable delete arms — indexed `workspace_id`
    /// column first, then JSONB-only legacy rows via UNION ctid (no bare OR).
    ///
    /// LAW-MIG / SPEC-111: under typed authority this still DELETEs residual
    /// legacy rows (write-stop blocks upsert/CREATE only). Wipe must not leave
    /// orphan fleet keys that fail iw2 / provenance-stamp verify forever.
    async fn clear_workspace(&self, workspace_id: &uuid::Uuid) -> Result<usize> {
        if self.skip_legacy_mutate_if_absent("Clear workspace").await? {
            return Ok(0);
        }
        let pool = self.pool.get().await?;
        let ws = workspace_id.to_string();

        let sql = format!(
            r#"
            DELETE FROM {table}
            WHERE ctid IN (
                SELECT ctid FROM {table} WHERE workspace_id = $1
                UNION
                SELECT ctid FROM {table}
                WHERE metadata->>'workspace_id' = $1
                  AND workspace_id IS DISTINCT FROM $1
            )
            "#,
            table = self.table_name
        );

        match sqlx::query(&sql).bind(&ws).execute(&pool).await {
            Ok(result) => Ok(result.rows_affected() as usize),
            Err(e) => {
                Self::map_legacy_mutate_err(e, "Clear workspace", &self.table_name)?;
                Ok(0)
            }
        }
    }

    /// SPEC-047 P1a: wipe all vectors for a document on force_reindex / re-ingest.
    ///
    /// SPEC-090 F-090-09: four sargable delete arms via UNION ctid (no bare OR).
    async fn delete_by_document(&self, document_id: &str) -> Result<usize> {
        if document_id.is_empty() {
            return Ok(0);
        }
        if self
            .skip_legacy_mutate_if_absent("Delete by document")
            .await?
        {
            return Ok(0);
        }
        let pool = self.pool.get().await?;
        let chunk_prefix = format!("{document_id}-chunk-%");
        let sql = format!(
            r#"
            DELETE FROM {table}
            WHERE ctid IN (
                SELECT ctid FROM {table} WHERE document_id = $1
                UNION
                SELECT ctid FROM {table}
                WHERE metadata->>'document_id' = $1
                  AND document_id IS DISTINCT FROM $1
                UNION
                SELECT ctid FROM {table}
                WHERE metadata->>'source_document_id' = $1
                  AND document_id IS DISTINCT FROM $1
                  AND COALESCE(metadata->>'document_id', '') IS DISTINCT FROM $1
                UNION
                SELECT ctid FROM {table}
                WHERE id LIKE $2
                  AND document_id IS DISTINCT FROM $1
                  AND COALESCE(metadata->>'document_id', '') IS DISTINCT FROM $1
                  AND COALESCE(metadata->>'source_document_id', '') IS DISTINCT FROM $1
            )
            "#,
            table = self.table_name
        );
        match sqlx::query(&sql)
            .bind(document_id)
            .bind(&chunk_prefix)
            .execute(&pool)
            .await
        {
            Ok(result) => Ok(result.rows_affected() as usize),
            Err(e) => {
                Self::map_legacy_mutate_err(e, "Delete by document", &self.table_name)?;
                Ok(0)
            }
        }
    }

    /// Query with metadata pre-filter (SPEC-007 Tier 2/3).
    ///
    /// Generates dynamic SQL WHERE clauses from MetadataFilter fields:
    /// - `document_ids` → checks both `document_id` column AND JSONB keys
    /// - `tenant_id` → checks `tenant_id` column (falls back to JSONB)
    /// - `workspace_id` → checks `workspace_id` column (falls back to JSONB)
    ///
    /// Uses Tier 3 (column-based) if materialized columns exist, otherwise
    /// Tier 2 (JSONB extraction) as fallback.
    ///
    /// @implements SPEC-007 R-T2-01, R-T3-01
    /**
     * @dataop      DATA-PGVEC-VECTORS-ANN-QUERY-FILTERED-002
     * @engine      pgvector 0.8.x (secondary: postgres)
     * @intent      Tenant/workspace/document-scoped ANN with iterative_scan for post-filter recall.
     * @tables      eq_{ns}_vectors(embedding, tenant_id, workspace_id, document_id, metadata)
     * @indexes     HNSW/IVF + btree tenant/ws/doc; optional partial HNSW by workspace
     * @complexity  time: O(ef_search * log N) + iterative re-scan; space: O(K + max_scan_tuples)
     * @limits      - iterative_scan=relaxed_order; hnsw.max_scan_tuples=20000 default
     *              - Filter selectivity <<1 ⇒ over-fetch / recall risk without iterative_scan
     *              - Hard fail if ANN index missing (fail-closed DDL policy)
     * @scaling     Verified in e2e_spec061 / Q1 filtered paths
     * @tests       tests/data_layer/data_layer_limits.rs
     * @pgversions  16: ok | 17: ok | 18: ok
     * @docs        specs/088-data-layer/pgvector.md#data-pgvec-vectors-ann-query-filtered-002
     */
    async fn query_filtered(
        &self,
        query_embedding: &[f32],
        top_k: usize,
        filter_ids: Option<&[String]>,
        metadata_filter: Option<&MetadataFilter>,
    ) -> Result<Vec<VectorSearchResult>> {
        // SPEC-060: storage op histogram (op label only)
        let _timed = crate::TimedStorageOp::start_dataop(
            crate::dataop::DATA_PGVEC_VECTORS_ANN_QUERY_FILTERED_002,
        );
        self.validate_query_dimension(query_embedding)?;
        // Fast path: if no metadata filter, delegate to standard query.
        // #405 sibling: typed ANN is workspace-scoped — empty filter → empty
        // (never unfiltered legacy SELECT).
        let mf = match metadata_filter {
            Some(mf) if !mf.is_empty() => mf,
            _ => {
                if crate::vector_backend::vector_backend_reads_typed(
                    crate::vector_backend_from_env(),
                ) {
                    return Ok(Vec::new());
                }
                return self.query(query_embedding, top_k, filter_ids).await;
            }
        };

        // SPEC-091: typed authority — chunk queries from `chunk_embeddings`;
        // entity/rel from fleet tables. Never fall through to missing legacy
        // `eq_*_vectors` (42P01) when typed is on.
        if crate::vector_backend::vector_backend_reads_typed(crate::vector_backend_from_env()) {
            let vtype = mf
                .vector_type
                .as_deref()
                .unwrap_or("chunk")
                .to_ascii_lowercase();
            if let Some(ws) = mf.workspace_id.as_deref() {
                let pool = self.pool.get().await?;
                // Preferred filter alone when set — no env fallthrough into
                // another model's space. Empty preferred → env SSOT key.
                let model_candidates =
                    crate::serving_embedding_model_candidates(mf.embedding_model.as_deref());
                let query_dim = query_embedding.len() as i32;

                if vtype == "chunk" || vtype.is_empty() {
                    // Only short-circuit when filter is chunk (or unspecified
                    // workspace chunk search). Explicit entity/rel skip this.
                    if mf.vector_type.is_none()
                        || mf
                            .vector_type
                            .as_deref()
                            .is_some_and(|t| t.eq_ignore_ascii_case("chunk"))
                    {
                        let mut workspace_unresolvable = false;
                        for model in &model_candidates {
                            if !super::typed_read::embedding_model_registered(
                                &pool, model, query_dim,
                            )
                            .await?
                            {
                                continue;
                            }
                            let index =
                                super::super::chunk_embedding_index::PgChunkEmbeddingIndex::new(
                                    pool.clone(),
                                    model.clone(),
                                );
                            match super::typed_read::try_typed_chunk_query(
                                &pool,
                                &index,
                                query_embedding,
                                top_k,
                                ws,
                                filter_ids,
                                mf,
                            )
                            .await
                            {
                                Ok(Some(results)) => return Ok(results),
                                Ok(None) => {
                                    workspace_unresolvable = true;
                                    break;
                                }
                                Err(e) => {
                                    return Err(e);
                                }
                            }
                        }
                        if workspace_unresolvable {
                            return Ok(Vec::new());
                        }
                        // No candidate registered at this dim → authoritative empty.
                        return Ok(Vec::new());
                    }
                }

                if matches!(vtype.as_str(), "entity" | "relationship" | "relation") {
                    use crate::embedding_family::EmbeddingFamily;
                    use crate::traits::domain::{
                        FleetEmbeddingIndex, ModelId, VectorQuery, WorkspaceId,
                    };
                    let family = if vtype.starts_with("rel") {
                        EmbeddingFamily::Relationship
                    } else {
                        EmbeddingFamily::Entity
                    };
                    let ws_uuid = match uuid::Uuid::parse_str(ws) {
                        Ok(u) => u,
                        Err(_) => {
                            // Resolve by name like typed_read.
                            match sqlx::query_scalar::<_, uuid::Uuid>(
                                "SELECT workspace_id FROM workspaces WHERE name = $1 OR workspace_id::text = $1 LIMIT 1",
                            )
                            .bind(ws)
                            .fetch_optional(&pool)
                            .await
                            {
                                Ok(Some(u)) => u,
                                Ok(None) => return Ok(Vec::new()),
                                Err(e) => {
                                    return Err(StorageError::from(e));
                                }
                            }
                        }
                    };
                    let document_ids = mf.document_ids.as_ref().map(|ids| {
                        ids.iter()
                            .filter_map(|id| uuid::Uuid::parse_str(id).ok())
                            .collect::<Vec<_>>()
                    });
                    if mf.document_ids.as_ref().is_some_and(|ids| !ids.is_empty())
                        && document_ids.as_ref().is_some_and(Vec::is_empty)
                    {
                        return Ok(Vec::new());
                    }
                    let tenant_id = match mf.tenant_id.as_deref() {
                        Some(id) => match uuid::Uuid::parse_str(id) {
                            Ok(id) => Some(crate::traits::domain::TenantId::new(id)),
                            Err(_) => return Ok(Vec::new()),
                        },
                        None => None,
                    };
                    let req = VectorQuery {
                        model_id: ModelId(uuid::Uuid::nil()),
                        model_revision: "legacy-current".into(),
                        workspace_id: Some(WorkspaceId::new(ws_uuid)),
                        document_ids,
                        tenant_id,
                        modalities: mf.modalities.clone(),
                        filter_ids: filter_ids.map(<[String]>::to_vec),
                        vector_type: mf.vector_type.clone(),
                        embedding: query_embedding.to_vec(),
                        limit: top_k as u32,
                    };
                    for model in &model_candidates {
                        if !super::typed_read::embedding_model_registered(&pool, model, query_dim)
                            .await?
                        {
                            continue;
                        }
                        let fleet = super::super::fleet_embedding_index::PgFleetEmbeddingIndex::new(
                            pool.clone(),
                            model.clone(),
                        );
                        let scored = fleet.search(family, &req).await?;
                        let results = scored
                            .into_iter()
                            .map(|s| VectorSearchResult {
                                metadata: fleet_hit_metadata(
                                    family,
                                    &vtype,
                                    ws,
                                    model,
                                    &s.legacy_id,
                                ),
                                id: s.legacy_id,
                                score: s.score,
                            })
                            .collect();
                        return Ok(results);
                    }
                    return Ok(Vec::new());
                }
            }
            // Typed authority: after typed short-circuits, never SELECT legacy
            // (no workspace / unsupported type / unresolvable scope).
            return Ok(Vec::new());
        }

        if self.skip_legacy_read_if_absent("query_filtered").await? {
            return Ok(Vec::new());
        }

        // SPEC-090 F-090-05 / LAW-P1: never CREATE INDEX on the query path.
        // Probes are TTL-cached; ANN DDL is warmup / ingest only.
        let mut wave2_partial_ready = false;
        let mut workspace_row_count: Option<u64> = None;
        if let Some(ws) = mf.workspace_id.as_deref() {
            if let Some(cached) = super::super::workspace_probe_cache::get(&self.table_name, ws) {
                workspace_row_count = Some(cached.row_count);
                wave2_partial_ready = cached.partial_ann_ready;
            } else {
                let row_count = match self.count_workspace_rows(ws).await {
                    Ok(n) => n,
                    Err(e) => {
                        // Missing legacy table after write-stop / drop — empty.
                        tracing::debug!(
                            error = %e,
                            workspace = %ws,
                            "legacy workspace row count failed; treating as empty"
                        );
                        return Ok(Vec::new());
                    }
                };
                let partial_ready = if crate::hnsw_partial_by_workspace_enabled() {
                    self.partial_ann_index_exists(ws).await.unwrap_or(false)
                } else {
                    false
                };
                super::super::workspace_probe_cache::put(
                    &self.table_name,
                    ws,
                    row_count,
                    partial_ready,
                );
                workspace_row_count = Some(row_count);
                wave2_partial_ready = partial_ready;
            }
        }

        let pool = self.pool.get().await?;
        let embedding_str = Self::format_embedding(query_embedding);
        let emb_type = self.embedding_pg_type();

        let has_id_filter = filter_ids.map(|ids| !ids.is_empty()).unwrap_or(false);
        let filter_sql = mf.build_sql(has_id_filter, 2);
        let where_clause = if filter_sql.conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", filter_sql.conditions.join(" AND "))
        };

        // SPEC-090 F-090-06: couple exact reorder when iterative_scan is relaxed_order.
        let reorder = AnnExactReorderPolicy::for_search(
            super::super::HnswRuntimePolicy::from_env().iterative_scan_mode,
            top_k,
        );
        let tune_k = reorder.effective_candidate_k(top_k);
        let sql = crate::dataop::sql_comment(
            crate::dataop::DATA_PGVEC_VECTORS_ANN_QUERY_FILTERED_002,
            &build_ann_select_sql(
                &self.table_name,
                emb_type,
                &where_clause,
                filter_sql.next_param,
                top_k,
                &reorder,
            ),
        );

        // Dynamic parameter binding using raw query + manual bind chain
        // sqlx doesn't support truly dynamic args with query(), so we build
        // the query with the right number of bind slots and bind sequentially.
        use sqlx::postgres::PgArguments;
        use sqlx::Arguments;

        let mut args = PgArguments::default();
        args.add(&embedding_str)
            .map_err(|e| StorageError::Database(format!("Failed to bind embedding: {}", e)))?;

        if let Some(ids) = filter_ids {
            if !ids.is_empty() {
                let id_vec: Vec<String> = ids.to_vec();
                args.add(&id_vec).map_err(|e| {
                    StorageError::Database(format!("Failed to bind filter_ids: {}", e))
                })?;
            }
        }

        if let Some(doc_ids) = &mf.document_ids {
            let doc_vec: Vec<String> = doc_ids.clone();
            args.add(&doc_vec).map_err(|e| {
                StorageError::Database(format!("Failed to bind document_ids: {}", e))
            })?;
        }

        if let Some(tid) = &mf.tenant_id {
            args.add(tid)
                .map_err(|e| StorageError::Database(format!("Failed to bind tenant_id: {}", e)))?;
        }

        if let Some(wid) = &mf.workspace_id {
            args.add(wid).map_err(|e| {
                StorageError::Database(format!("Failed to bind workspace_id: {}", e))
            })?;
        }

        if let Some(vtype) = &mf.vector_type {
            args.add(vtype).map_err(|e| {
                StorageError::Database(format!("Failed to bind vector_type: {}", e))
            })?;
        }

        if let Some(modalities) = &mf.modalities {
            let mods: Vec<String> = modalities.clone();
            args.add(&mods)
                .map_err(|e| StorageError::Database(format!("Failed to bind modalities: {}", e)))?;
        }

        args.add(top_k as i32)
            .map_err(|e| StorageError::Database(format!("Failed to bind top_k: {}", e)))?;

        // Resolve capability BEFORE begin(): supports_iterative_scan may acquire a
        // second pool connection (OnceCell init). Doing that while holding a tx
        // deadlocks when pool is saturated (clients >= max_connections).
        let iterative_scan = self.supports_iterative_scan().await;

        // QW3: metadata pre-filter present -> raise recall AND enable iterative
        // scan (scoped to this transaction) so the post-filter LIMIT is met.
        // SPEC-090 F-090-27: SET LOCAL statement_timeout (LAW-H2).
        let mut conn = pool.acquire().await.map_err(|e| {
            StorageError::Connection(format!(
                "Failed to acquire connection for filtered query: {e}"
            ))
        })?;
        let timeout_ms = vector_query_statement_timeout_ms();
        let mut timed = LocalTimeoutTx::begin(&mut conn, timeout_ms).await?;

        for stmt in Self::search_tuning_statements(
            self.effective_index_type(),
            tune_k,
            true,
            iterative_scan,
        ) {
            sqlx::query(&stmt)
                .execute(timed.as_mut())
                .await
                .map_err(|e| StorageError::Database(format!("Failed to set search GUC: {}", e)))?;
        }

        // SPEC-067: prefer partial/HNSW over filter+Sort when Wave-2 columns-only applies.
        // SPEC-080 B3: skip bias on tiny workspace slices (let planner choose exact).
        let prefer_columns = crate::filter_column_policy::prefer_denorm_filter_columns();
        for stmt in Self::wave2_planner_bias_statements(
            prefer_columns,
            wave2_partial_ready,
            mf,
            workspace_row_count,
        ) {
            sqlx::query(&stmt)
                .execute(timed.as_mut())
                .await
                .map_err(|e| {
                    StorageError::Database(format!("Failed to set Wave-2 planner bias: {e}"))
                })?;
        }

        let rows = sqlx::query_with(&sql, args)
            .fetch_all(timed.as_mut())
            .await
            .map_err(|e| StorageError::Database(format!("Filtered vector query failed: {}", e)))?;

        timed.commit().await.map_err(|e| {
            StorageError::Database(format!("Failed to commit filtered query tx: {}", e))
        })?;

        let results: Vec<VectorSearchResult> = rows
            .iter()
            .map(|row| {
                let id: String = row.get("id");
                let score: f64 = row.get("score");
                let metadata: serde_json::Value = row.get("metadata");
                VectorSearchResult {
                    id,
                    score: score as f32,
                    metadata,
                }
            })
            .collect();

        // SPEC-091 IP2: serving fence (default on; explicit off disables).
        let results =
            super::super::serving_fence_query::apply_serving_fence(&pool, results).await?;

        Ok(results)
    }

    fn supports_native_text_search(&self) -> bool {
        true
    }

    async fn text_search_filtered(
        &self,
        query_text: &str,
        top_k: usize,
        filter_ids: Option<&[String]>,
        metadata_filter: Option<&MetadataFilter>,
    ) -> Result<Vec<VectorSearchResult>> {
        // SPEC-060: storage op histogram (op label only)
        let _timed = crate::TimedStorageOp::start("text_search_filtered");
        // #405 / SPEC-091: typed authority → chunks.content_tsv (never eq_*_vectors).
        if crate::vector_backend::vector_backend_reads_typed(crate::vector_backend_from_env()) {
            let results = self
                .typed_chunks_text_search_filtered(query_text, top_k, filter_ids, metadata_filter)
                .await?;
            let pool = self.pool.get().await?;
            return super::super::serving_fence_query::apply_serving_fence(&pool, results).await;
        }
        // Legacy rollback: probe before SELECT so Postgres never logs 42P01.
        if !self.legacy_vectors_relation_exists_cached().await? {
            return Err(StorageError::Database(format!(
                "Postgres FTS unavailable: legacy vectors relation {} absent \
                 (set EDGEQUAKE_VECTOR_BACKEND=typed_embeddings)",
                self.table_name
            )));
        }
        let results = self
            .postgres_text_search_filtered(query_text, top_k, filter_ids, metadata_filter)
            .await?;
        // SPEC-091 IP2: serving fence (default on; explicit off disables).
        let pool = self.pool.get().await?;
        super::super::serving_fence_query::apply_serving_fence(&pool, results).await
    }

    async fn bm25_search_filtered(
        &self,
        req: &crate::traits::Bm25Request<'_>,
        metadata_filter: Option<&MetadataFilter>,
    ) -> Result<Option<Vec<VectorSearchResult>>> {
        let _timed = crate::TimedStorageOp::start("bm25_search_filtered");
        let hits = self.typed_chunks_bm25_search(req, metadata_filter).await?;
        match hits {
            Some(hits) => {
                let pool = self.pool.get().await?;
                super::super::serving_fence_query::apply_serving_fence(&pool, hits)
                    .await
                    .map(Some)
            }
            None => Ok(None),
        }
    }

    async fn warmup_workspace_ann(&self, workspace_id: &str) -> Result<bool> {
        // Inherent method on PgVectorStorage (ddl.rs) — avoid trait recursion.
        PgVectorStorage::ensure_hot_workspace_ann(self, workspace_id).await
    }
}

/// Metadata attached to a fleet (SPEC-091) entity/relationship ANN hit.
///
/// Query modes select hits by `metadata["type"]` and read relationship
/// endpoints from `src_id` / `tgt_id` / `relation_type`, the same keys the
/// legacy vector rows carry. Without them every fleet hit is dropped before it
/// reaches the context.
fn fleet_hit_metadata(
    family: crate::embedding_family::EmbeddingFamily,
    vtype: &str,
    ws: &str,
    model: &str,
    legacy_id: &str,
) -> serde_json::Value {
    use crate::embedding_family::{
        entity_name_from_legacy_id, parse_relationship_legacy_key, EmbeddingFamily,
    };
    let mut meta = serde_json::json!({
        "vector_type": vtype,
        "workspace_id": ws,
        "embedding_model": model,
    });
    let obj = meta.as_object_mut().expect("json object");
    match family {
        EmbeddingFamily::Relationship => {
            obj.insert("type".into(), "relationship".into());
            if let Some((src, tgt, rel_type)) = parse_relationship_legacy_key(legacy_id) {
                obj.insert("src_id".into(), src.into());
                obj.insert("tgt_id".into(), tgt.into());
                obj.insert("relation_type".into(), rel_type.into());
            }
        }
        EmbeddingFamily::Entity => {
            obj.insert("type".into(), "entity".into());
            if let Some(name) = entity_name_from_legacy_id(legacy_id) {
                obj.insert("entity_name".into(), name.into());
            }
        }
        EmbeddingFamily::Report => {
            obj.insert("type".into(), "community_report".into());
        }
    }
    meta
}

#[cfg(test)]
mod embeddings_by_ids_sql {
    use super::EMBEDDINGS_BY_IDS_SQL;

    #[test]
    fn lookup_uses_the_leakproof_key_and_does_not_assume_1536() {
        assert!(EMBEDDINGS_BY_IDS_SQL.contains("c.legacy_chunk_key = wanted.key"));
        assert!(EMBEDDINGS_BY_IDS_SQL.contains("c.id = wanted.id"));
        assert!(EMBEDDINGS_BY_IDS_SQL.contains("OFFSET 0"));
        assert!(!EMBEDDINGS_BY_IDS_SQL.contains("metadata->>'legacy_chunk_key'"));
        assert!(!EMBEDDINGS_BY_IDS_SQL.contains("halfvec(1536)"));
        assert!(EMBEDDINGS_BY_IDS_SQL.contains("dimensions DESC"));
    }
}

#[cfg(test)]
mod fleet_hit_metadata_tests {
    use super::fleet_hit_metadata;
    use crate::embedding_family::EmbeddingFamily;

    // Query modes filter ANN hits on `metadata["type"]` (see
    // `edgequake_query::vector_filter::filter_by_type`); fleet hits must carry it.
    #[test]
    fn entity_hit_carries_type_and_entity_name() {
        let m = fleet_hit_metadata(EmbeddingFamily::Entity, "entity", "ws", "m", "entity:ALICE");
        assert_eq!(m["type"], "entity");
        assert_eq!(m["vector_type"], "entity");
        assert_eq!(m["entity_name"], "ALICE");
    }

    #[test]
    fn relationship_hit_carries_type_and_endpoints() {
        let m = fleet_hit_metadata(
            EmbeddingFamily::Relationship,
            "relation",
            "ws",
            "m",
            "ALICE->BOB:KNOWS",
        );
        assert_eq!(m["type"], "relationship");
        assert_eq!(m["src_id"], "ALICE");
        assert_eq!(m["tgt_id"], "BOB");
        assert_eq!(m["relation_type"], "KNOWS");
    }
}
