//! `tool_dendrogram_topic_hierarchy` (Phase 8).
use std::sync::atomic::Ordering;

use libgrammstein::topic::Topic;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};
use sqlx::Row;

use crate::context::SystemContext;
use crate::mcp::server::DendrogramTopicHierarchyParams;
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err};

/// Render the persisted hierarchy without returning centroid embeddings. The
/// centroids are useful to the extractor, but including every vector in an MCP
/// response would dominate the payload and obscure the tree structure.
fn hierarchy_json(topics: &[Topic]) -> Vec<Value> {
    topics
        .iter()
        .map(|topic| {
            json!({
                "id": topic.id.as_u32(),
                "parent_id": topic.parent_id.map(|id| id.as_u32()),
                "children": topic
                    .children
                    .iter()
                    .map(|id| id.as_u32())
                    .collect::<Vec<_>>(),
                "level": topic.level,
                "keywords": topic.keywords,
                "description": topic.description,
                "document_count": topic.document_count,
                "coherence": topic.coherence,
            })
        })
        .collect()
}

pub async fn run(
    ctx: &SystemContext,
    params: DendrogramTopicHierarchyParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;

    let project_id: Option<i32> = sqlx::query_scalar("SELECT id FROM projects WHERE name = $1")
        .bind(&params.project)
        .fetch_optional(pool)
        .await
        .map_err(|e| McpError::internal_error(format!("project lookup: {e}"), None))?;
    let project_id = project_id.ok_or_else(|| {
        McpError::invalid_params(format!("project not found: {}", params.project), None)
    })?;

    let row = sqlx::query(
        "SELECT dendrogram_blob, ctfidf_keywords, generated_at
         FROM topic_dendrograms WHERE project_id = $1",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| McpError::internal_error(format!("dendrogram lookup: {e}"), None))?;

    match row {
        Some(r) => {
            let blob: Vec<u8> = r.try_get("dendrogram_blob").map_err(|e| {
                McpError::internal_error(format!("decode dendrogram_blob column: {e}"), None)
            })?;
            let topics: Vec<Topic> =
                crate::bincode_compat::deserialize_varint(&blob).map_err(|e| {
                    McpError::internal_error(format!("decode dendrogram_blob payload: {e}"), None)
                })?;
            let keywords: serde_json::Value = r.try_get("ctfidf_keywords").map_err(|e| {
                McpError::internal_error(format!("decode ctfidf_keywords: {e}"), None)
            })?;
            let generated_at: chrono::DateTime<chrono::Utc> = r
                .try_get("generated_at")
                .map_err(|e| McpError::internal_error(format!("decode generated_at: {e}"), None))?;
            json_result(&json!({
                "project": params.project,
                "topic_count": topics.len(),
                "topics": hierarchy_json(&topics),
                "ctfidf_keywords": keywords,
                "generated_at": generated_at.to_rfc3339(),
            }))
        }
        None => json_result(&json!({
            "project": params.project,
            "guidance": "No dendrogram persisted yet. Wait for the topic_dendrogram \
                         cron to run (default 12 h)."
        })),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use libgrammstein::topic::TopicId;

    use super::*;

    fn sample_topics() -> Vec<Topic> {
        let mut root = Topic::new(TopicId::new(10));
        root.children = vec![TopicId::new(1), TopicId::new(2)];
        root.keywords = vec![("graphs".to_string(), 0.75)];
        root.description = "Graph analysis".to_string();
        root.centroid = Some(Arc::from(vec![0.25_f32, 0.75].into_boxed_slice()));
        root.document_count = 4;
        root.coherence = Some(0.8);

        let mut child = Topic::new(TopicId::new(1));
        child.parent_id = Some(root.id);
        child.level = 1;
        child.document_count = 2;
        vec![root, child]
    }

    #[test]
    fn persisted_topic_hierarchy_round_trips_through_varint_wire_format() {
        let topics = sample_topics();
        let blob = crate::bincode_compat::serialize_varint(&topics).expect("encode topics");
        let decoded: Vec<Topic> =
            crate::bincode_compat::deserialize_varint(&blob).expect("decode topics");

        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].id, TopicId::new(10));
        assert_eq!(decoded[0].children, topics[0].children);
        assert_eq!(decoded[0].centroid.as_deref(), Some(&[0.25, 0.75][..]));
    }

    #[test]
    fn hierarchy_response_contains_tree_metadata_but_omits_centroids() {
        let rendered = hierarchy_json(&sample_topics());

        assert_eq!(rendered[0]["id"], 10);
        assert_eq!(rendered[0]["children"], json!([1, 2]));
        assert_eq!(rendered[0]["document_count"], 4);
        assert_eq!(rendered[1]["parent_id"], 10);
        assert!(rendered[0].get("centroid").is_none());
    }
}
