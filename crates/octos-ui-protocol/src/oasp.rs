//! OUP v2 wire types for OASP v0.3.0 semantic KV & engine control (`oasp.control.v1`).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OaspEngineLoadDto {
    pub active_slots: usize,
    pub max_slots: usize,
    pub waiting_count: usize,
    pub prefill_queue_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l1_occupancy_pct: Option<f64>,
    pub overload: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OaspAnchorSummaryDto {
    pub boundary_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_count: Option<u64>,
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OaspStatusParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OaspStatusResult {
    pub session_id: String,
    pub active: bool,
    pub semantic_v1: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_ctx_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_load: Option<OaspEngineLoadDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OaspAnchorsListParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OaspAnchorsListResult {
    pub session_id: String,
    pub anchors: Vec<OaspAnchorSummaryDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OaspAnchorPrefetchParams {
    pub session_id: String,
    pub boundary_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OaspAnchorDropParams {
    pub session_id: String,
    pub boundary_id: String,
    #[serde(default)]
    pub unpin: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oasp_status_roundtrip() {
        let res = OaspStatusResult {
            session_id: "ses_1".into(),
            active: true,
            semantic_v1: true,
            route_label: Some("DS4F B1".into()),
            server_ctx_id: Some("ctx-1".into()),
            engine_load: Some(OaspEngineLoadDto {
                active_slots: 2,
                max_slots: 64,
                waiting_count: 0,
                prefill_queue_tokens: 0,
                l1_occupancy_pct: Some(12.5),
                overload: false,
            }),
        };
        let v = serde_json::to_value(&res).unwrap();
        let back: OaspStatusResult = serde_json::from_value(v).unwrap();
        assert!(back.semantic_v1);
        assert_eq!(back.engine_load.unwrap().max_slots, 64);
    }
}
