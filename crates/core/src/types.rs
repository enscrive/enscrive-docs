//! Subset of the public Enscrive API types we depend on.
//!
//! Source of truth: enscrive-developer/crates/types-api/src/lib.rs.
//! Field names and JSON shape match upstream. We define our own copies
//! here so this crate does not pull in the entire Enscrive workspace.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// -- Corpora --

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CorpusDetail {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub document_count: u64,
    #[serde(default)]
    pub embedding_count: u64,
    #[serde(default)]
    pub dimensions: u32,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub default_voice_id: Option<String>,
    #[serde(default)]
    pub pending_count: u32,
    #[serde(default)]
    pub dirty: bool,
}

// -- Voices --

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct VoiceConfigApi {
    pub chunking_strategy: String,
    #[serde(default)]
    pub parameters: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_id: Option<String>,
    #[serde(default)]
    pub score_threshold: Option<f32>,
    #[serde(default)]
    pub default_limit: Option<u32>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct VoiceDetail {
    pub id: String,
    pub name: String,
    pub config: VoiceConfigApi,
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CreateVoiceApiRequest {
    pub name: String,
    pub config: VoiceConfigApi,
}

/// Body for `PUT /v1/voices/{id}` (full-replace semantics).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct UpdateVoiceApiRequest {
    pub config: VoiceConfigApi,
}

/// Response from `DELETE /v1/voices/{id}`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DeleteVoiceResponse {
    pub deleted: bool,
    pub voice_id: String,
}

// -- Create / Delete corpus --

/// Body for `POST /v1/corpora`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CreateCorpusRequest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub embedding_model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<u32>,
}

/// Response from `DELETE /v1/corpora/{id}`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DeleteCorpusResponse {
    pub deleted: bool,
    pub corpus_id: String,
}

// -- Ingest --

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IngestDocument {
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub metadata: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fingerprint: String,
}

/// How `POST /v1/ingest` reconciles a document id that already has stored
/// chunks. The server requires it: a request with no `mode` is refused
/// `400 mode_required` (there is no default; an absent mode used to mean
/// append, which kept the rows of text the caller meant to replace).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum IngestMode {
    /// Add to what is stored under the document id.
    Append,
    /// Make the stored document equal this request: unchanged positions are
    /// skipped (not embedded again, not charged again), changed positions are
    /// replaced, positions past the new end are removed.
    Replace,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IngestRequest {
    pub corpus_id: String,
    pub documents: Vec<IngestDocument>,
    pub mode: IngestMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_id: Option<String>,
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_batch: Option<bool>,
}

/// Response from `POST /v1/ingest` under the async-by-default contract
/// (ENS-628 / /v1 platform-wide policy 2026-05-14): the server validates
/// cheaply, enqueues a background import job, and answers `202 Accepted`
/// with this object instead of the old synchronous SSE-array-of-events
/// shape. There is no synchronous per-document event stream any more —
/// the client polls `poll_url` (`GET /v1/jobs/{job_id}`) until the job
/// reaches a terminal `status`. Mirrors
/// `enscrive-developer::types_api::JobLaunchResponse` exactly (job_id,
/// status, poll_url — no other fields on the wire).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct JobLaunchResponse {
    pub job_id: String,
    pub status: String,
    pub poll_url: String,
}

/// Subset of `enscrive-developer::types_api::ImportJobResponse`
/// (`GET /v1/jobs/{job_id}`) that the docs client needs to poll an ingest
/// job to completion and summarize the outcome. `#[serde(default)]` on
/// non-identifying fields tolerates upstream additions/omissions; extra
/// upstream fields are simply ignored by struct deserialization.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ImportJobStatus {
    pub id: String,
    pub status: String,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub progress_percent: f32,
    #[serde(default)]
    pub total_documents: i32,
    #[serde(default)]
    pub documents_ingested: i32,
    #[serde(default)]
    pub documents_failed: i32,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Terminal outcome of an ingest, produced by polling the background job
/// to completion. Returned by [`crate::EnscriveClient::ingest`].
#[derive(Clone, Debug)]
pub struct IngestSummary {
    pub job_id: String,
    /// Terminal server status string (e.g. `complete`, `failed`).
    pub status: String,
    pub documents_ingested: i32,
    pub documents_failed: i32,
    pub error_message: Option<String>,
    pub warnings: Vec<String>,
}

// -- Search --

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SearchQuery {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corpus_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filters: Option<SearchFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score_threshold: Option<f32>,
    pub include_vectors: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granularity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oversample_factor: Option<u32>,
    #[serde(default)]
    pub extended_results: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_floor: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hybrid_alpha: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SearchFilter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default)]
    pub metadata: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SearchResultItem {
    pub id: String,
    pub document_id: String,
    pub corpus_id: String,
    pub score: f32,
    pub content: String,
    #[serde(default)]
    pub metadata: HashMap<String, String>,
    #[serde(default)]
    pub vector: Option<Vec<f32>>,
    #[serde(default)]
    pub chunk_index: Option<u32>,
    #[serde(default)]
    pub below_threshold: bool,
}

/// Request body for POST /v1/voices/search — voice-tuned search.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SearchWithVoiceBody {
    pub query: String,
    pub voice_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corpus_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    pub include_vectors: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<SearchFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granularity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oversample_factor: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_threshold: Option<f32>,
    #[serde(default)]
    pub extended_results: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_floor: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hybrid_alpha: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SearchResults {
    pub results: Vec<SearchResultItem>,
    #[serde(default)]
    pub query_vector: Option<Vec<f32>>,
    #[serde(default)]
    pub search_time_ms: u64,
    #[serde(default)]
    pub embed_time_ms: u64,
    #[serde(default)]
    pub total_candidates: u32,
    #[serde(default)]
    pub applied_granularity: Option<String>,
    #[serde(default)]
    pub applied_dimensions: Option<u32>,
    #[serde(default)]
    pub threshold_applied: f32,
    #[serde(default)]
    pub results_above_threshold: i32,
}
