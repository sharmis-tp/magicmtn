//! Standalone computers with a private, interactive terminal inside the guest.
use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::post,
    Extension, Json, Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use magicmtn_engine::{
    provider_connections::{dispatch_store, Binding},
    sandboxes::{self, ApiError, SandboxPolicy, ServiceState, WorkspaceMember},
};
use magicmtn_sdk::plugin::{Operation, Value as ProviderValue};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

type Reply = Result<Json<Value>, ApiError>;
type Member = Option<Extension<WorkspaceMember>>;

pub(super) fn router(state: ServiceState, policy: Arc<dyn SandboxPolicy>) -> Router {
    let private = Router::new()
        .route("/v1/sandboxes/private", post(create))
        .route("/v1/sandboxes/:id/terminals/:program", post(attach))
        .route("/v1/sandboxes/:id/terminals/:program/poll", post(poll))
        .layer(Extension(policy.clone()))
        .with_state(state.clone());
    sandboxes::router(state, policy).merge(private)
}

async fn create(
    State(state): State<ServiceState>,
    Extension(policy): Extension<Arc<dyn SandboxPolicy>>,
    member: Member,
    Json(body): Json<sandboxes::Create>,
) -> Reply {
    // Ownership is part of the immutable creation receipt, including on retries.
    let owner = member.map(|Extension(WorkspaceMember(id))| id);
    let workspace = json!({"kind":"private","owner":owner});
    let record = sandboxes::create_record(state, body, Some(workspace), policy.as_ref()).await?;
    Ok(Json(policy.public_record(record)))
}

#[derive(Deserialize)]
struct Size {
    cols: u16,
    rows: u16,
}

#[derive(Deserialize)]
struct Poll {
    client_id: Uuid,
    seq: u64,
    cursor: u64,
    input: String,
    #[serde(flatten)]
    size: Size,
}

fn invalid() -> ApiError {
    (StatusCode::BAD_REQUEST, "invalid terminal request".into())
}

fn unavailable() -> ApiError {
    (
        StatusCode::BAD_GATEWAY,
        "The terminal requires Python 3, bounded execution and background processes.".into(),
    )
}

async fn attach(
    State(state): State<ServiceState>,
    Path((id, program)): Path<(String, String)>,
    member: Member,
    Json(size): Json<Size>,
) -> Reply {
    let body = json!({"attach": true, "client_id": Uuid::new_v4()});
    exchange(state, member, id, program, size, body).await
}

async fn poll(
    State(state): State<ServiceState>,
    Path((id, program)): Path<(String, String)>,
    member: Member,
    Json(poll): Json<Poll>,
) -> Reply {
    if poll.seq == 0 || poll.input.len() > 32 * 1024 || B64.decode(&poll.input).is_err() {
        return Err(invalid());
    }
    let body = json!({"client_id": poll.client_id, "seq": poll.seq, "cursor": poll.cursor, "input": poll.input});
    exchange(state, member, id, program, poll.size, body).await
}

async fn exchange(
    state: ServiceState,
    member: Member,
    id: String,
    program: String,
    size: Size,
    mut body: Value,
) -> Reply {
    if !matches!(program.as_str(), "shell" | "codex" | "claude") || size.cols == 0 || size.rows == 0
    {
        return Err(invalid());
    }
    let record = sandboxes::resolve_visible(&state.store, &id, member.as_deref()).await?;
    if !sandboxes::private_computer(&record) {
        return Err((
            StatusCode::CONFLICT,
            "Use `magic computer new --private` before signing in to an agent.".into(),
        ));
    }
    let sandbox = sandboxes::execution_sandbox(&record)?;
    let binding: Binding =
        serde_json::from_value(record["metadata"]["_magicmtn_connection"].clone())
            .map_err(|_| unavailable())?;
    body["cols"] = json!(size.cols);
    body["rows"] = json!(size.rows);
    let args = arguments(&program, &body);
    let result = dispatch_store(
        &state.store,
        &state.registry,
        &binding,
        record["metadata"]["_magicmtn_scope"]
            .as_str()
            .ok_or_else(unavailable)?,
        Operation::SandboxExecBounded {
            sandbox,
            command: "python3".into(),
            args,
            timeout_ms: 4000,
            max_output_bytes: 16384,
        },
        Duration::from_secs(15),
        false,
    )
    .await;
    let Ok(ProviderValue::Exec(output)) = result else {
        return Err(unavailable());
    };
    if output.timed_out || output.truncated || output.exit_code != Some(0) {
        return Err(unavailable());
    }
    let frame: Value = serde_json::from_str(&output.stdout).map_err(|_| unavailable())?;
    if let Some(error) = frame["error"].as_str() {
        let message = match error {
            "missing" => "The requested program is missing. Use an image with the agent installed.",
            "replaced" => "Another terminal connected to this session.",
            _ => "Terminal disconnected. Run the same command to reconnect.",
        };
        return Err((StatusCode::CONFLICT, message.into()));
    }
    // Never let guest output direct the CLI to a different URL or supply a bearer token.
    if body["attach"] == true {
        return Ok(Json(json!({"client_id":body["client_id"], "cursor":0})));
    }
    Ok(Json(frame))
}

fn arguments(program: &str, body: &Value) -> Vec<String> {
    let mut args = vec![
        "-I".into(),
        "-c".into(),
        include_str!("../runtime/terminal_client.py").into(),
        program.into(),
    ];
    // Only transfer the supervisor at attach. Each provider argument is at most 2 KiB.
    let mut payload = body.clone();
    if body["attach"] == true {
        payload["source"] = json!(include_str!("../runtime/terminal.py"));
    }
    for chunk in payload.to_string().as_bytes().chunks(1500) {
        args.push(B64.encode(chunk));
    }
    args
}
