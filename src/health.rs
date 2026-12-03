//! Serve bot health, command previews, and match PNGs over HTTP.
//!
//! Routes share API/cache/render services and in-memory performance metrics.
//! Preview requests can invoke backend HTTP and Chromium rendering.
//! refs: doc: documents/05-operations/runbooks/discord-bot.md

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use twilight_gateway::ShardState;

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};

use crate::api::{ApiClient, HistoryFilters};
use crate::cache::RenderCache;
use crate::image::ImageService;

/// Passive, same-process gateway metadata. Never retain event payloads or sessions.
pub struct GatewayHealth {
    instance: String,
    inner: Mutex<GatewayObservation>,
}

struct GatewayObservation {
    enabled: bool,
    state: &'static str,
    epoch: u64,
    interval: Option<Duration>,
    sent: Option<Instant>,
    acknowledged: Option<Instant>,
    oldest_pending: Option<Instant>,
    periods: u32,
    observed: Instant,
}

impl GatewayHealth {
    pub fn new(enabled: bool) -> Self {
        Self {
            instance: uuid::Uuid::new_v4().to_string(),
            inner: Mutex::new(GatewayObservation {
                enabled,
                state: if enabled { "disconnected" } else { "disabled" },
                epoch: 0,
                interval: None,
                sent: None,
                acknowledged: None,
                oldest_pending: None,
                periods: 0,
                observed: Instant::now(),
            }),
        }
    }

    pub fn reset(&self, state: &'static str) {
        let mut value = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        value.state = state;
        value.interval = None;
        value.sent = None;
        value.acknowledged = None;
        value.oldest_pending = None;
        value.periods = 0;
        value.observed = Instant::now();
    }

    pub fn hello(&self, interval_ms: u64) {
        let mut value = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        value.epoch = value.epoch.saturating_add(1);
        value.interval = (interval_ms > 0).then(|| Duration::from_millis(interval_ms));
        value.sent = None;
        value.acknowledged = None;
        value.oldest_pending = None;
        value.periods = 0;
    }

    /// Called after every SDK poll, including Pending. SDK accepted ACK periods
    /// exclude unsolicited ACKs. Keep the oldest pending send: Twilight accepts
    /// any inbound event for its reconnect rule, whereas ACK health is stricter.
    pub fn observe_poll(
        &self,
        state: ShardState,
        sent: Option<Instant>,
        received: Option<Instant>,
        periods: u32,
        now: Instant,
    ) {
        let mut value = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        value.observed = now;
        value.state = match state {
            ShardState::Active => "active",
            ShardState::Identifying => "identifying",
            ShardState::Resuming => "resuming",
            ShardState::Disconnected { .. } => "disconnected",
            ShardState::FatallyClosed => "fatal",
        };
        if matches!(
            state,
            ShardState::Disconnected { .. } | ShardState::FatallyClosed
        ) {
            value.interval = None;
            value.sent = None;
            value.acknowledged = None;
            value.oldest_pending = None;
            value.periods = 0;
            return;
        }
        if periods < value.periods {
            value.acknowledged = None;
            value.oldest_pending = None;
            value.periods = 0;
        }
        if sent != value.sent {
            value.sent = sent;
            if let Some(sent) = sent {
                value.oldest_pending.get_or_insert(sent);
            }
        }
        if periods > value.periods {
            if let Some(received) = received {
                value.acknowledged = Some(received);
                value.oldest_pending = None;
                value.periods = periods;
            }
        }
    }

    fn snapshot(&self, now: Instant) -> serde_json::Value {
        let value = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let age = |instant: Option<Instant>| {
            instant.map(|instant| {
                now.saturating_duration_since(instant)
                    .as_millis()
                    .min(u64::MAX as u128) as u64
            })
        };
        let interval = value
            .interval
            .map(|interval| interval.as_millis().min(u64::MAX as u128) as u64);
        let sent_age = age(value.sent);
        let pending_age = age(value.oldest_pending);
        let ack_overdue = interval
            .zip(pending_age)
            .is_some_and(|(limit, age)| age >= limit);
        let send_overdue = interval
            .zip(sent_age)
            .is_some_and(|(limit, age)| age >= limit);
        let ready = value.enabled
            && value.state == "active"
            && value.epoch > 0
            && interval.is_some()
            && value.periods > 0
            && value.acknowledged.is_some()
            && value.sent.is_some()
            && !ack_overdue
            && !send_overdue;
        serde_json::json!({"schema_version":1,"instance_id":self.instance,"enabled":value.enabled,
            "state":value.state,"connection_epoch":value.epoch,"authenticated_ready":value.state=="active",
            "heartbeat_interval_ms":interval,"last_heartbeat_sent_age_ms":sent_age,
            "last_ack_age_ms":age(value.acknowledged),"outstanding_ack_age_ms":pending_age,
            "accepted_ack_count":value.periods,"observer_age_ms":age(Some(value.observed)),
            "ack_overdue":ack_overdue,"send_overdue":send_overdue,"ready":ready})
    }
}

// ── Shared state ──────────────────────────────────────────────────────────────

/// Shared state injected via Router::with_state so all routes see the same
/// ApiClient + RenderCache + metrics.  Atomic counters are wrapped in Arc so
/// AppState can implement Clone (required by axum's Router state machinery).
/// refs: doc: documents/05-operations/runbooks/discord-bot.md
#[derive(Clone)]
/// Share API, render cache, optional image service, and atomic command/latency metrics
/// among health and preview routes.
/// Clones retain the same Arc-owned services and counters; new instances start their counters at zero.
/// refs: doc: documents/05-operations/runbooks/discord-bot.md
pub struct AppState {
    pub api: Arc<ApiClient>,
    pub render_cache: Arc<RenderCache>,
    pub image_service: Option<Arc<ImageService>>,
    pub gateway: Arc<GatewayHealth>,

    // Metrics (wrapped in Arc so AppState: Clone)
    commands_processed: Arc<AtomicU64>,
    last_latency_ms: Arc<AtomicU64>,
    total_latency_ms: Arc<AtomicU64>,
}

impl AppState {
    /// Create the health + preview server state.
    ///
    /// Own the supplied Arc services and initialize fresh shared atomic metrics to zero; no
    /// listener is opened.
    ///
    /// I/O: `Arc<ApiClient>`, `Arc<RenderCache>`, `Option<Arc<ImageService>>` -> `AppState`
    /// refs: doc: documents/05-operations/runbooks/discord-bot.md
    pub fn new(
        api: Arc<ApiClient>,
        render_cache: Arc<RenderCache>,
        image_service: Option<Arc<ImageService>>,
        gateway: Arc<GatewayHealth>,
    ) -> Self {
        Self {
            api,
            render_cache,
            image_service,
            gateway,
            commands_processed: Arc::new(AtomicU64::new(0)),
            last_latency_ms: Arc::new(AtomicU64::new(0)),
            total_latency_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Record a completed command dispatch (ms).
    /// refs: none
    fn record(&self, latency_ms: u64) {
        self.commands_processed.fetch_add(1, Ordering::Relaxed);
        self.last_latency_ms.store(latency_ms, Ordering::Relaxed);
        self.total_latency_ms
            .fetch_add(latency_ms, Ordering::Relaxed);
    }

    /// Build the /health metrics sub-object.
    /// refs: none
    fn health_metrics(&self) -> serde_json::Value {
        let cmds = self.commands_processed.load(Ordering::Relaxed);
        let total = self.total_latency_ms.load(Ordering::Relaxed);
        let last = self.last_latency_ms.load(Ordering::Relaxed);
        let avg = total.checked_div(cmds).unwrap_or(0);
        let entries = self.render_cache.entry_count();
        let bytes = self.render_cache.approximate_bytes();

        serde_json::json!({
            "commands_processed": cmds,
            "last_latency_ms": last,
            "avg_latency_ms": avg,
            "cache_entries": entries,
            "cache_bytes": bytes
        })
    }
}

// ── Spawn helper ─────────────────────────────────────────────────────────────

/// Start the health + preview server and return a JoinHandle.
///
/// Spawn a Tokio task that binds 0.0.0.0 on the supplied port and serves health, root, match-image,
/// and command-preview GET routes. Bind/serve errors are returned through the JoinHandle; requires
/// an active Tokio runtime.
///
/// I/O: `u16` (port), `Arc<ApiClient>`, `Arc<RenderCache>`, `Option<Arc<ImageService>>` -> `JoinHandle<Result<(), std::io::Error>>`
/// refs: doc: documents/05-operations/runbooks/discord-bot.md
pub fn spawn_server(
    port: u16,
    api: Arc<ApiClient>,
    render_cache: Arc<RenderCache>,
    image_service: Option<Arc<ImageService>>,
    gateway: Arc<GatewayHealth>,
) -> tokio::task::JoinHandle<Result<(), std::io::Error>> {
    let state = AppState::new(api, render_cache, image_service, gateway);
    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/", get(root_handler))
        .route("/matches/:id/image", get(match_image_handler))
        .route("/preview/cmd/:cmd", get(preview_cmd_handler))
        .with_state(state);

    tokio::spawn(async move {
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
        tracing::info!(port, "Health server started");
        axum::serve(listener, app).await?;
        Ok(())
    })
}

// ── Handlers ─────────────────────────────────────────────────────────────────

async fn health_handler(State(state): State<AppState>) -> Json<serde_json::Value> {
    let render = state.image_service.as_ref().map(|service| {
        let snapshot = service.snapshot();
        serde_json::json!({
            "active": snapshot.queue.active,
            "queued": snapshot.queue.queued,
            "completed": snapshot.queue.completed,
            "failed": snapshot.queue.failed,
            "deduplicated": snapshot.queue.deduplicated,
            "cache_entries": snapshot.cache_entries,
            "cache_bytes": snapshot.cache_bytes,
            "render_retries": snapshot.render_retries,
            "browser_recoveries": snapshot.browser_recoveries,
            "render_attempt_timeout_ms": snapshot.render_attempt_timeout_ms,
            "duration_ms": {
                "last": snapshot.queue.duration_ms.last,
                "average": snapshot.queue.duration_ms.average,
                "p95": snapshot.queue.duration_ms.p95,
                "max": snapshot.queue.duration_ms.max
            }
        })
    });
    Json(serde_json::json!({
        "status": "ok",
        "service": "paladinscat-discord-bot",
        "bot_mode": "rust",
        "metrics": state.health_metrics(),
        "gateway": state.gateway.snapshot(Instant::now()),
        "render": render
    }))
}

async fn root_handler() -> String {
    "PaladinsCat Discord Bot — Health OK".to_string()
}

async fn match_image_handler(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let started = Instant::now();
    if !(6..=20).contains(&id.len()) || !id.chars().all(|c| c.is_ascii_digit()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "Enter a valid numeric match ID."})),
        )
            .into_response();
    }
    let Some(images) = &state.image_service else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "The match renderer is unavailable."})),
        )
            .into_response();
    };

    let rendered = if let Some(png) = images.cached_match(&id).await {
        Ok(png)
    } else {
        match state.api.match_info(&id).await {
            Ok(record) => images.render_match(&record).await,
            Err(error) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({"error": error.message})),
                )
                    .into_response();
            }
        }
    };
    match rendered {
        Ok(png) => {
            state.record(started.elapsed().as_millis() as u64);
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "image/png"),
                    (header::CACHE_CONTROL, "private, max-age=60"),
                ],
                png,
            )
                .into_response()
        }
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": error.to_string()})),
        )
            .into_response(),
    }
}

/// Dispatch GET /preview/cmd/:cmd with command-specific string query parameters.
///
/// Dispatches the same API pipeline as the Discord slash-command handlers, but
/// returns JSON instead of Discord embeds.
/// refs: endpoints: GET /preview/cmd/:cmd
async fn preview_cmd_handler(
    State(state): State<AppState>,
    Path(cmd): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let start = Instant::now();

    let result = match cmd.as_str() {
        "player" => preview_player(&state, &params).await,
        "match" => preview_match(&state, &params).await,
        "history" => preview_history(&state, &params).await,
        "current" => preview_current(&state, &params).await,
        "loadout" => preview_loadout(&state, &params).await,
        "champion" => preview_champion(&state, &params).await,
        "maps" => preview_maps(&state, &params).await,
        "composition" => preview_composition(&state, &params).await,
        "items" => preview_items(&state, &params).await,
        "champions" => preview_player_champions(&state, &params).await,
        "leaderboard" => preview_leaderboard(&state, &params).await,
        "activity" => preview_activity(&state).await,
        "status" => preview_status(&state).await,
        "random" => preview_random(&state, &params).await,
        unknown => {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            state.record(elapsed_ms);
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("Unknown preview command: {}", unknown),
                    "supported": ["player", "match", "history", "current", "loadout", "champion", "champions", "leaderboard", "activity", "status", "random", "maps", "composition", "items"],
                    "latency_ms": elapsed_ms
                })),
            );
        }
    };

    let elapsed_ms = start.elapsed().as_millis() as u64;
    state.record(elapsed_ms);

    // Attach latency metadata
    let mut response = result;
    if let Some(obj) = response.as_object_mut() {
        obj.insert("latency_ms".into(), serde_json::json!(elapsed_ms));
    }

    (StatusCode::OK, Json(response))
}

// ── Helper: param extraction ────────────────────────────────────────────────

fn param<'a>(params: &'a HashMap<String, String>, key: &str) -> Option<&'a String> {
    params.get(key)
}

fn param_int(params: &HashMap<String, String>, key: &str, default: usize) -> usize {
    params
        .get(key)
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn json_id(value: Option<&serde_json::Value>) -> Option<String> {
    match value? {
        serde_json::Value::String(value) => Some(value.clone()),
        serde_json::Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

// ── Preview implementations ──────────────────────────────────────────────────

/// /preview/cmd/player?name=xxx
/// refs: none
async fn preview_player(state: &AppState, params: &HashMap<String, String>) -> serde_json::Value {
    let name = param(params, "name");
    match name {
        Some(n) => match state.api.player(n).await {
            Ok(val) => serde_json::json!({ "type": "player", "data": val }),
            Err(_) => {
                serde_json::json!({ "type": "player", "error": format!("Player '{}' not found", n) })
            }
        },
        None => {
            serde_json::json!({ "type": "player", "error": "Missing required parameter: name" })
        }
    }
}

/// /preview/cmd/match?id=xxx
/// refs: none
async fn preview_match(state: &AppState, params: &HashMap<String, String>) -> serde_json::Value {
    let id = param(params, "id");
    match id {
        Some(i) => match state.api.match_info(i).await {
            Ok(val) => serde_json::json!({ "type": "match", "data": val }),
            Err(_) => {
                serde_json::json!({ "type": "match", "error": format!("Match '{}' not found", i) })
            }
        },
        None => serde_json::json!({ "type": "match", "error": "Missing required parameter: id" }),
    }
}

/// /preview/cmd/history?name=xxx
/// refs: none
async fn preview_history(state: &AppState, params: &HashMap<String, String>) -> serde_json::Value {
    let name = param(params, "name");
    match name {
        Some(n) => match state.api.player(n).await {
            Ok(val) => {
                let Some(id) = json_id(val.get("id")) else {
                    return serde_json::json!({ "type": "history", "error": format!("Player '{}' not found", n) });
                };
                let filters = HistoryFilters {
                    queue_id: params.get("queue").cloned(),
                    champion_id: match params.get("champion") {
                        Some(champion) => state.api.champion_id(champion).await.ok().flatten(),
                        None => None,
                    },
                    win_status: params.get("result").cloned(),
                    offset: param_int(params, "page", 1).saturating_sub(1) * 10,
                };
                match state
                    .api
                    .player_history(
                        &id,
                        10,
                        &filters,
                        params.get("refresh").is_some_and(|value| value == "true"),
                    )
                    .await
                {
                    Ok(rows) => serde_json::json!({
                        "type": "history",
                        "player": n,
                        "data": val,
                        "history": rows
                    }),
                    Err(_) => {
                        serde_json::json!({ "type": "history", "error": "Failed to fetch match history" })
                    }
                }
            }
            Err(_) => {
                serde_json::json!({ "type": "history", "error": format!("Player '{}' not found", n) })
            }
        },
        None => {
            serde_json::json!({ "type": "history", "error": "Missing required parameter: name" })
        }
    }
}

/// /preview/cmd/current?name=xxx
/// refs: none
async fn preview_current(state: &AppState, params: &HashMap<String, String>) -> serde_json::Value {
    let name = param(params, "name");
    match name {
        Some(n) => match state.api.live_match(n).await {
            Ok(val) => serde_json::json!({ "type": "current", "data": val }),
            Err(_) => {
                serde_json::json!({ "type": "current", "error": format!("Player '{}' not found", n) })
            }
        },
        None => {
            serde_json::json!({ "type": "current", "error": "Missing required parameter: name" })
        }
    }
}

/// /preview/cmd/champion?name=xxx   (or no name → list all champions)
/// refs: none
async fn preview_champion(state: &AppState, params: &HashMap<String, String>) -> serde_json::Value {
    let name = param(params, "name");
    match name {
        Some(n) => {
            let scope = param(params, "lobby")
                .map(|s| s.as_str())
                .unwrap_or("global");
            match state.api.champion_page_data(&n.to_lowercase(), scope).await {
                Ok(val) => serde_json::json!({ "type": "champion", "data": val }),
                Err(_) => {
                    serde_json::json!({ "type": "champion", "error": format!("Champion '{}' not found", n) })
                }
            }
        }
        None => match state.api.champion_names().await {
            Ok(names) => serde_json::json!({ "type": "champion", "data": names }),
            Err(_) => {
                serde_json::json!({ "type": "champion", "error": "Failed to fetch champions" })
            }
        },
    }
}

/// /preview/cmd/loadout?name=xxx&champion=xxx
/// refs: none
async fn preview_loadout(state: &AppState, params: &HashMap<String, String>) -> serde_json::Value {
    let name = param(params, "name");
    let champion = param(params, "champion");
    match (name, champion) {
        (Some(n), Some(c)) => match state.api.player(n).await {
            Ok(val) => {
                let Some(id) = json_id(val.get("id")) else {
                    return serde_json::json!({ "type": "loadout", "error": format!("Player '{}' not found", n) });
                };
                match state.api.loadouts(&id).await {
                    Ok(loadouts) => {
                        let champ_loadouts: Vec<_> = loadouts
                            .iter()
                            .filter(|lo| {
                                lo.get("champion_name")
                                    .and_then(|v| v.as_str())
                                    .map(|name| name.eq_ignore_ascii_case(c))
                                    .unwrap_or(false)
                            })
                            .collect();
                        serde_json::json!({
                            "type": "loadout",
                            "player": n,
                            "champion": c,
                            "data": val,
                            "loadouts": champ_loadouts
                        })
                    }
                    Err(_) => {
                        serde_json::json!({ "type": "loadout", "error": "Failed to fetch loadouts" })
                    }
                }
            }
            Err(_) => {
                serde_json::json!({ "type": "loadout", "error": format!("Player '{}' not found", n) })
            }
        },
        _ => {
            serde_json::json!({ "type": "loadout", "error": "Missing required parameters: name, champion" })
        }
    }
}

/// /preview/cmd/maps?limit=N
/// refs: none
async fn preview_maps(state: &AppState, params: &HashMap<String, String>) -> serde_json::Value {
    let limit = param_int(params, "limit", 10);
    match state.api.ranked_maps(limit).await {
        Ok(rows) => serde_json::json!({ "type": "maps", "data": rows }),
        Err(_) => serde_json::json!({ "type": "maps", "error": "Failed to fetch map stats" }),
    }
}

/// /preview/cmd/composition?limit=N
/// refs: none
async fn preview_composition(
    state: &AppState,
    params: &HashMap<String, String>,
) -> serde_json::Value {
    let limit = param_int(params, "limit", 10);
    match state.api.ranked_compositions(limit).await {
        Ok(rows) => serde_json::json!({ "type": "composition", "data": rows }),
        Err(_) => {
            serde_json::json!({ "type": "composition", "error": "Failed to fetch composition stats" })
        }
    }
}

/// /preview/cmd/items?limit=N
/// refs: none
async fn preview_items(state: &AppState, params: &HashMap<String, String>) -> serde_json::Value {
    let limit = param_int(params, "limit", 10);
    let scope = params.get("lobby").map(String::as_str).unwrap_or("global");
    match state.api.ranked_items(scope, limit).await {
        Ok(rows) => serde_json::json!({ "type": "items", "data": rows }),
        Err(_) => serde_json::json!({ "type": "items", "error": "Failed to fetch item stats" }),
    }
}

async fn preview_player_champions(
    state: &AppState,
    params: &HashMap<String, String>,
) -> serde_json::Value {
    let Some(name) = param(params, "name") else {
        return serde_json::json!({"type":"champions","error":"Missing required parameter: name"});
    };
    match state.api.resolve_player(name).await {
        Ok(player) => match json_id(player.get("id")) {
            Some(id) => match state.api.player_champions(&id).await {
                Ok(rows) => serde_json::json!({"type":"champions","player":player,"data":rows}),
                Err(error) => serde_json::json!({"type":"champions","error":error.message}),
            },
            None => serde_json::json!({"type":"champions","error":"Player not found"}),
        },
        Err(error) => serde_json::json!({"type":"champions","error":error.message}),
    }
}

async fn preview_leaderboard(
    state: &AppState,
    params: &HashMap<String, String>,
) -> serde_json::Value {
    let category = params
        .get("category")
        .map(String::as_str)
        .unwrap_or("performance");
    let metric = params.get("metric").map(String::as_str).or(Some("dpm"));
    let role = params.get("role").map(String::as_str);
    let champion_id = match params.get("champion") {
        Some(name) => state.api.champion_id(name).await.ok().flatten(),
        None => None,
    };
    match state
        .api
        .leaderboard(category, metric, role, champion_id.as_deref())
        .await
    {
        Ok(data) => serde_json::json!({"type":"leaderboard","data":data}),
        Err(error) => serde_json::json!({"type":"leaderboard","error":error.message}),
    }
}

async fn preview_activity(state: &AppState) -> serde_json::Value {
    match state.api.activity().await {
        Ok(data) => serde_json::json!({"type":"activity","data":data}),
        Err(error) => serde_json::json!({"type":"activity","error":error.message}),
    }
}

async fn preview_status(state: &AppState) -> serde_json::Value {
    match state.api.status().await {
        Ok(data) => serde_json::json!({"type":"status","data":data}),
        Err(error) => serde_json::json!({"type":"status","error":error.message}),
    }
}

async fn preview_random(state: &AppState, params: &HashMap<String, String>) -> serde_json::Value {
    let kind = params.get("kind").map(String::as_str).unwrap_or("champion");
    if kind == "map" {
        return match state.api.ranked_maps(50).await {
            Ok(rows) => serde_json::json!({"type":"random","kind":"map","candidates":rows}),
            Err(error) => serde_json::json!({"type":"random","error":error.message}),
        };
    }
    match state.api.champions().await {
        Ok(data) => serde_json::json!({"type":"random","kind":kind,"candidates":data}),
        Err(error) => serde_json::json!({"type":"random","error":error.message}),
    }
}

#[cfg(test)]
mod gateway_tests {
    use super::*;

    #[test]
    fn readiness_requires_current_hello_active_and_sdk_accepted_ack() {
        let tracker = GatewayHealth::new(true);
        let start = Instant::now();
        tracker.hello(1000);
        tracker.observe_poll(ShardState::Active, Some(start), None, 0, start);
        assert_eq!(tracker.snapshot(start)["ready"], false);
        // An unsolicited ACK does not increment SDK periods and cannot admit readiness.
        tracker.observe_poll(ShardState::Active, Some(start), Some(start), 0, start);
        assert_eq!(tracker.snapshot(start)["ready"], false);
        tracker.observe_poll(ShardState::Active, Some(start), Some(start), 1, start);
        assert_eq!(tracker.snapshot(start)["ready"], true);
        tracker.observe_poll(ShardState::Resuming, Some(start), Some(start), 1, start);
        assert_eq!(tracker.snapshot(start)["ready"], false);
    }

    #[test]
    fn new_sends_preserve_ack_and_oldest_pending_deadline() {
        let tracker = GatewayHealth::new(true);
        let start = Instant::now();
        tracker.hello(1000);
        tracker.observe_poll(ShardState::Active, Some(start), Some(start), 1, start);
        let next = start + Duration::from_millis(900);
        tracker.observe_poll(ShardState::Active, Some(next), None, 1, next);
        let snapshot = tracker.snapshot(next);
        assert_eq!(snapshot["last_ack_age_ms"], 900);
        assert_eq!(snapshot["ready"], true);
        // Further sends/non-ACK events cannot reset the missing ACK deadline.
        let later = start + Duration::from_millis(1800);
        tracker.observe_poll(ShardState::Active, Some(later), None, 1, later);
        let expired = tracker.snapshot(start + Duration::from_millis(1900));
        assert_eq!(expired["ack_overdue"], true);
        assert_eq!(expired["ready"], false);
    }

    #[test]
    fn frozen_poll_loop_new_hello_and_backoff_cannot_reuse_old_ready() {
        let tracker = GatewayHealth::new(true);
        let start = Instant::now();
        tracker.hello(1000);
        tracker.observe_poll(ShardState::Active, Some(start), Some(start), 1, start);
        assert_eq!(
            tracker.snapshot(start + Duration::from_millis(1000))["send_overdue"],
            true
        );
        tracker.hello(1000);
        assert_eq!(tracker.snapshot(start)["ready"], false);
        tracker.observe_poll(ShardState::Active, Some(start), Some(start), 1, start);
        tracker.observe_poll(ShardState::FatallyClosed, None, None, 1, start);
        assert_eq!(tracker.snapshot(start)["ready"], false);
        assert_eq!(
            tracker.snapshot(start)["last_ack_age_ms"],
            serde_json::Value::Null
        );
        tracker.reset("backoff");
        assert_eq!(tracker.snapshot(start)["ready"], false);
        assert_eq!(
            GatewayHealth::new(false).snapshot(start)["state"],
            "disabled"
        );
        let encoded = tracker.snapshot(start).to_string();
        for forbidden in [
            "token",
            "session_id",
            "sequence",
            "guild",
            "user",
            "resume_url",
        ] {
            assert!(!encoded.contains(forbidden));
        }
    }
}
