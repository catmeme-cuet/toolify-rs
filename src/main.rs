// SPDX-License-Identifier: GPL-3.0-or-later
// 基于 FunnyCups 的 Toolify 协议重写, 保留原项目的 GPL 许可.
mod config;
mod parser;
mod transform;
mod usage;

use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Response, Sse,
    },
    routing::{get, post},
    Json, Router,
};
use config::Config;
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
use parser::{StreamEvent, StreamParser};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use uuid::Uuid;

const RESPONSE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone)]
struct AppState {
    config: Arc<Config>,
    client: reqwest::Client,
    trigger: Arc<str>,
    tokens: Arc<usage::TokenCounter>,
}

struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(error_body(
                &self.1,
                if self.0.is_client_error() {
                    "invalid_request_error"
                } else {
                    "upstream_error"
                },
            )),
        )
            .into_response()
    }
}
fn error_body(message: &str, kind: &str) -> Value {
    json!({"error":{"message":message,"type":kind,"code":kind}})
}
fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message.into())
}
fn upstream_error(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_GATEWAY, message.into())
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// 比较所有候选密钥, 避免匹配位置影响提前返回时间.
fn authenticate(headers: &HeaderMap, state: &AppState) -> Result<String, ApiError> {
    let key = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    let matched = state
        .config
        .client_authentication
        .allowed_keys
        .iter()
        .fold(0u8, |acc, allowed| {
            acc | key.as_bytes().ct_eq(allowed.as_bytes()).unwrap_u8()
        });
    if key.is_empty() || matched == 0 {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "Invalid or missing Bearer API key".into(),
        ));
    }
    Ok(key.to_owned())
}
async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(
        json!({"status":"Toolify is running","version":env!("CARGO_PKG_VERSION"),"config":{
            "upstream_services_count":state.config.upstream_services.len(),
            "models_count":state.config.models().len(),
            "features":{"function_calling":state.config.features.enable_function_calling,
            "stream_tool_calls":state.config.features.stream_tool_calls}
        }}),
    )
}
async fn models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    authenticate(&headers, &state)?;
    Ok(Json(
        json!({"object":"list","data":state.config.models().iter().map(|id|
        json!({"id":id,"object":"model","created":0,"owned_by":"toolify","root":id,"parent":null})
    ).collect::<Vec<_>>()}),
    ))
}

// 只重试尚未获得响应的连接或超时错误, 已返回状态码和流式片段不重放.
async fn send_upstream(
    state: &AppState,
    url: &str,
    key: &str,
    body: &Value,
) -> Result<reqwest::Response, ApiError> {
    let retries = state.config.server.upstream_retry_attempts;
    for attempt in 0..=retries {
        let response = state
            .client
            .post(url)
            .bearer_auth(key)
            .json(body)
            .header(
                "Accept",
                if body["stream"].as_bool().unwrap_or(false) {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            )
            .send()
            .await;
        match response {
            Ok(response) if response.status().is_success() => return Ok(response),
            Ok(response) => {
                let status = StatusCode::from_u16(response.status().as_u16())
                    .unwrap_or(StatusCode::BAD_GATEWAY);
                return Err(ApiError(
                    status,
                    format!("Upstream returned HTTP {}", status.as_u16()),
                ));
            }
            Err(error) if attempt < retries && (error.is_connect() || error.is_timeout()) => {
                let delay =
                    state.config.server.upstream_retry_base_delay * 2f64.powi(attempt as i32);
                tokio::time::sleep(Duration::from_secs_f64(delay.min(30.0))).await;
            }
            Err(_) => return Err(upstream_error("Upstream connection failed or timed out")),
        }
    }
    Err(upstream_error("Upstream retry limit reached"))
}
async fn read_json(response: reqwest::Response) -> Result<Value, ApiError> {
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| upstream_error("Failed to read upstream response"))?;
        if bytes.len() + chunk.len() > RESPONSE_LIMIT {
            return Err(upstream_error("Upstream response exceeds 16 MiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| upstream_error("Upstream returned invalid JSON"))
}

async fn chat(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    let client_key = authenticate(&headers, &state)?;
    let Json(original) = body.map_err(|_| bad_request("Request body must be valid JSON"))?;
    let model = original["model"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_request("model must be a nonempty string"))?
        .to_owned();
    if original.get("stream").is_some_and(|v| !v.is_boolean()) {
        return Err(bad_request("stream must be a boolean"));
    }
    let streaming = original["stream"].as_bool().unwrap_or(false);
    let transform_enabled = transform::should_transform(&original, &state.config);
    if transform_enabled
        && state.config.features.enable_fc_error_retry
        && original["n"].as_u64().unwrap_or(1) != 1
    {
        return Err(bad_request("Function call error retry requires n=1"));
    }
    let (service, actual_model) = state.config.route(&model).map_err(bad_request)?;
    let url = format!(
        "{}/chat/completions",
        service.base_url.trim_end_matches('/')
    );
    let key = if state.config.features.key_passthrough {
        client_key
    } else {
        service.api_key.clone()
    };
    let mut prepared =
        transform::prepare(&original, &state.config, &state.trigger).map_err(bad_request)?;
    prepared["model"] = json!(actual_model);
    let response = send_upstream(&state, &url, &key, &prepared).await?;
    let tools = original["tools"].as_array().cloned().unwrap_or_else(|| {
        original["functions"]
            .as_array()
            .map(|functions| {
                functions
                    .iter()
                    .map(|function| json!({"type":"function","function":function}))
                    .collect()
            })
            .unwrap_or_default()
    });
    if !streaming {
        let mut result = read_json(response).await?;
        state
            .tokens
            .fill_usage(&mut result, &prepared["messages"], &model);
        if transform_enabled {
            result = convert_with_retry(&state, &url, &key, &prepared, result, &tools).await?;
        }
        state
            .tokens
            .fill_usage(&mut result, &prepared["messages"], &model);
        return Ok(Json(result).into_response());
    }
    let buffered = transform_enabled
        && (!state.config.features.stream_tool_calls
            || state.config.features.enable_fc_error_retry);
    if buffered {
        // 错误重试模式必须先验证完整工具调用, 防止客户端收到无法撤回的参数片段.
        let mut result = collect_stream(response, &model).await?;
        state
            .tokens
            .fill_usage(&mut result, &prepared["messages"], &model);
        let mut result = convert_with_retry(&state, &url, &key, &prepared, result, &tools).await?;
        state
            .tokens
            .fill_usage(&mut result, &prepared["messages"], &model);
        let include_usage = original["stream_options"]["include_usage"]
            .as_bool()
            .unwrap_or(false);
        let events = buffered_events(&result, include_usage);
        return Ok(Sse::new(futures_util::stream::iter(
            events.into_iter().map(Ok::<_, Infallible>),
        ))
        .keep_alive(KeepAlive::default())
        .into_response());
    }
    let include_usage = original["stream_options"]["include_usage"]
        .as_bool()
        .unwrap_or(false);
    Ok(Sse::new(live_events(
        state,
        response,
        model,
        prepared,
        tools,
        transform_enabled,
        include_usage,
    ))
    .keep_alive(KeepAlive::default())
    .into_response())
}

// 每个 choice 都独立解析和验证, 保留 reasoning_content 等上游扩展字段.
fn convert_result(result: &mut Value, trigger: &str, tools: &[Value]) -> Result<(), String> {
    let choices = result["choices"]
        .as_array_mut()
        .ok_or("Upstream response is missing choices")?;
    for choice in choices {
        let content = choice["message"]["content"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let calls = parser::parse_calls(&content, trigger)?;
        if !calls.is_empty() {
            transform::validate_calls(&calls, tools)?;
            let prefix = parser::visible_content(&content, trigger);
            choice["message"]["content"] = if prefix.trim().is_empty() {
                Value::Null
            } else {
                json!(prefix.trim_end())
            };
            choice["message"]["tool_calls"] = json!(calls);
            choice["finish_reason"] = json!("tool_calls");
        }
    }
    Ok(())
}
async fn convert_with_retry(
    state: &AppState,
    url: &str,
    key: &str,
    prepared: &Value,
    mut result: Value,
    tools: &[Value],
) -> Result<Value, ApiError> {
    let mut retry_body = prepared.clone();
    retry_body["stream"] = json!(false);
    retry_body.as_object_mut().unwrap().remove("stream_options");
    let attempts = if state.config.features.enable_fc_error_retry {
        state.config.features.fc_error_retry_max_attempts
    } else {
        0
    };
    for attempt in 0..=attempts {
        let mut converted = result.clone();
        match convert_result(&mut converted, &state.trigger, tools) {
            Ok(()) => return Ok(converted),
            Err(error) if attempt < attempts => {
                let raw = result["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or("");
                let prompt = transform::retry_prompt(raw, &error, &state.config);
                let messages = retry_body["messages"].as_array_mut().unwrap();
                messages.push(json!({"role":"assistant","content":raw}));
                messages.push(json!({"role":"user","content":prompt}));
                result = read_json(send_upstream(state, url, key, &retry_body).await?).await?;
            }
            Err(error) => {
                return Err(upstream_error(format!(
                    "Invalid upstream tool call: {error}"
                )))
            }
        }
    }
    Err(upstream_error("Function call retry limit reached"))
}
fn data_event(value: &Value) -> Event {
    Event::default().data(value.to_string())
}
fn chunk(
    id: &str,
    created: u64,
    model: &str,
    index: u64,
    delta: Value,
    finish: Option<&str>,
) -> Value {
    json!({"id":id,"object":"chat.completion.chunk","created":created,"model":model,
        "choices":[{"index":index,"delta":delta,"finish_reason":finish}]})
}
fn buffered_events(result: &Value, include_usage: bool) -> Vec<Event> {
    let id = result["id"].as_str().unwrap_or("chatcmpl-toolify");
    let model = result["model"].as_str().unwrap_or("");
    let created = result["created"].as_u64().unwrap_or_else(now);
    let mut events = Vec::new();
    if let Some(choices) = result["choices"].as_array() {
        for choice in choices {
            let index = choice["index"].as_u64().unwrap_or(0);
            let mut delta = choice["message"].clone();
            if let Some(calls) = delta["tool_calls"].as_array_mut() {
                for (i, call) in calls.iter_mut().enumerate() {
                    call["index"] = json!(i);
                }
            }
            events.push(data_event(&chunk(id, created, model, index, delta, None)));
            events.push(data_event(&chunk(
                id,
                created,
                model,
                index,
                json!({}),
                Some(choice["finish_reason"].as_str().unwrap_or("stop")),
            )));
        }
    }
    if include_usage {
        events.push(data_event(&json!({"id":id,"object":"chat.completion.chunk","created":created,"model":model,"choices":[],"usage":result["usage"]})));
    }
    events.push(Event::default().data("[DONE]"));
    events
}

// 在 SSE 解码前限制原始字节, 防止没有事件结束符的响应无限占用缓冲区.
fn bounded_bytes(
    response: reqwest::Response,
) -> impl Stream<Item = Result<Vec<u8>, std::io::Error>> + Send {
    async_stream::try_stream! {
        let mut source = response.bytes_stream();
        let mut size = 0usize;
        while let Some(bytes) = source.next().await {
            let bytes = bytes.map_err(std::io::Error::other)?;
            size = size.saturating_add(bytes.len());
            if size > RESPONSE_LIMIT {
                Err(std::io::Error::other("Upstream stream exceeds 16 MiB"))?;
            }
            yield bytes.to_vec();
        }
    }
}

// 使用 SSE 解码库处理 UTF-8 和事件边界, 网络分块不直接等同于 JSON 分块.
async fn collect_stream(response: reqwest::Response, model: &str) -> Result<Value, ApiError> {
    let events = bounded_bytes(response).eventsource();
    futures_util::pin_mut!(events);
    let mut result = json!({"id":format!("chatcmpl-{}",Uuid::new_v4().simple()),"object":"chat.completion","created":now(),"model":model,"choices":[]});
    let mut choices: BTreeMap<u64, Value> = BTreeMap::new();
    let mut size = 0;
    while let Some(event) = events.next().await {
        let event =
            event.map_err(|_| upstream_error("Invalid or interrupted upstream SSE stream"))?;
        if event.data.trim() == "[DONE]" {
            break;
        }
        size += event.data.len();
        if size > RESPONSE_LIMIT {
            return Err(upstream_error("Upstream stream exceeds 16 MiB"));
        }
        let value: Value = serde_json::from_str(&event.data)
            .map_err(|_| upstream_error("Invalid JSON in upstream SSE event"))?;
        if value.get("error").is_some() {
            return Err(upstream_error("Upstream SSE reported an error"));
        }
        for field in ["id", "created", "model", "usage"] {
            if !value[field].is_null() {
                result[field] = value[field].clone();
            }
        }
        if let Some(items) = value["choices"].as_array() {
            for item in items {
                let index = item["index"].as_u64().unwrap_or(0);
                let choice = choices.entry(index).or_insert_with(|| json!({"index":index,"message":{"role":"assistant","content":""},"finish_reason":null}));
                if let Some(delta) = item["delta"].as_object() {
                    for (field, value) in delta {
                        if let Some(text) = value.as_str() {
                            if field == "role" {
                                choice["message"][field] = value.clone();
                            } else {
                                let previous = choice["message"][field].as_str().unwrap_or("");
                                choice["message"][field] = json!(format!("{previous}{text}"));
                            }
                        } else if !value.is_null() {
                            choice["message"][field] = value.clone();
                        }
                    }
                }
                if !item["finish_reason"].is_null() {
                    choice["finish_reason"] = item["finish_reason"].clone();
                }
            }
        }
    }
    if choices.is_empty() || choices.values().any(|v| v["finish_reason"].is_null()) {
        return Err(upstream_error("Upstream stream ended before completion"));
    }
    result["choices"] = json!(choices.into_values().collect::<Vec<_>>());
    Ok(result)
}

struct LiveChoice {
    parser: StreamParser,
    raw: String,
    finish: Option<String>,
}
fn parser_delta(event: StreamEvent) -> Value {
    match event {
        StreamEvent::Content(content) => json!({"content":content}),
        StreamEvent::ToolDelta(tool) => json!({"tool_calls":[tool]}),
    }
}
fn live_events(
    state: AppState,
    response: reqwest::Response,
    model: String,
    prepared: Value,
    tools: Vec<Value>,
    transformed: bool,
    include_usage: bool,
) -> impl Stream<Item = Result<Event, Infallible>> + Send {
    async_stream::stream! {
        let source = bounded_bytes(response).eventsource();
        futures_util::pin_mut!(source);
        let mut id = format!("chatcmpl-{}", Uuid::new_v4().simple());
        let mut created = now();
        let mut choices: BTreeMap<u64, LiveChoice> = BTreeMap::new();
        let mut usage = Value::Null;
        let mut reasoning = String::new();
        let mut received_bytes = 0usize;
        let mut failure: Option<String> = None;
        while let Some(event) = source.next().await {
            let event = match event { Ok(event) => event, Err(_) => { failure = Some("Upstream SSE connection interrupted or exceeded size limit".into()); break; } };
            if event.data.trim() == "[DONE]" { break; }
            received_bytes += event.data.len();
            if received_bytes > RESPONSE_LIMIT { failure = Some("Upstream stream exceeds 16 MiB".into()); break; }
            let value: Value = match serde_json::from_str(&event.data) {
                Ok(value) => value, Err(_) => { failure = Some("Invalid upstream SSE JSON".into()); break; }
            };
            if value.get("error").is_some() { failure = Some("Upstream SSE reported an error".into()); break; }
            if let Some(upstream_id) = value["id"].as_str() { id = upstream_id.to_owned(); }
            if let Some(timestamp) = value["created"].as_u64() { created = timestamp; }
            if !value["usage"].is_null() { usage = value["usage"].clone(); }
            if let Some(items) = value["choices"].as_array() {
                for item in items {
                    let index = item["index"].as_u64().unwrap_or(0);
                    let choice = choices.entry(index).or_insert_with(|| LiveChoice {
                        parser: StreamParser::new(&state.trigger), raw: String::new(), finish: None,
                    });
                    let mut delta = item["delta"].clone();
                    if !delta.is_object() { delta = json!({}); }
                    if let Some(text) = delta["reasoning_content"].as_str() { reasoning.push_str(text); }
                    if let Some(text) = delta["content"].as_str() { choice.raw.push_str(text); }
                    if transformed {
                        let content = delta.as_object_mut().unwrap().remove("content");
                        if !delta.as_object().unwrap().is_empty() {
                            yield Ok(data_event(&chunk(&id, created, &model, index, delta, None)));
                        }
                        if let Some(text) = content.as_ref().and_then(Value::as_str) {
                            for event in choice.parser.feed(text) {
                                yield Ok(data_event(&chunk(&id, created, &model, index, parser_delta(event), None)));
                            }
                        }
                    } else if !delta.as_object().unwrap().is_empty() {
                        yield Ok(data_event(&chunk(&id, created, &model, index, delta, None)));
                    }
                    if let Some(reason) = item["finish_reason"].as_str() { choice.finish = Some(reason.into()); }
                }
            }
        }
        if failure.is_none() && (choices.is_empty() || choices.values().any(|v| v.finish.is_none())) {
            failure = Some("Upstream stream ended before completion".into());
        }
        if failure.is_none() {
            for (index, choice) in &mut choices {
                if transformed {
                    match choice.parser.finish() {
                        Ok(events) => for event in events {
                            yield Ok(data_event(&chunk(&id, created, &model, *index, parser_delta(event), None)));
                        },
                        Err(error) => { failure = Some(error); break; }
                    }
                    match parser::parse_calls(&choice.raw, &state.trigger).and_then(|calls| transform::validate_calls(&calls, &tools)) {
                        Ok(()) => {}, Err(error) => { failure = Some(error); break; }
                    }
                }
                let finish = if transformed && choice.parser.has_calls() { "tool_calls" } else { choice.finish.as_deref().unwrap_or("stop") };
                yield Ok(data_event(&chunk(&id, created, &model, *index, json!({}), Some(finish))));
            }
        }
        if let Some(error) = failure {
            yield Ok(data_event(&error_body(&error, "upstream_error")));
        } else if include_usage {
            let completion: String = choices.values().map(|v| v.raw.as_str()).collect();
            let mut result = json!({"usage":usage,"choices":[{"message":{"content":completion,"reasoning_content":reasoning}}]});
            state.tokens.fill_usage(&mut result, &prepared["messages"], &model);
            yield Ok(data_event(&json!({"id":id,"object":"chat.completion.chunk","created":created,"model":model,"choices":[],"usage":result["usage"]})));
        }
        yield Ok(Event::default().data("[DONE]"));
    }
}

// 配置在监听端口前完成校验, 认证信息从不进入请求日志.
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut path = std::env::var("TOOLIFY_CONFIG").unwrap_or_else(|_| "config.yaml".into());
    let mut check_config = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => path = args.next().ok_or("--config requires a path")?,
            "--check-config" => check_config = true,
            "--version" | "-V" => {
                println!("toolify-rs {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                println!("toolify-rs [--config PATH] [--check-config] [--version]");
                return Ok(());
            }
            _ => return Err(format!("Unknown argument: {arg}").into()),
        }
    }
    let config = Config::load(&path).map_err(|e| format!("Configuration error: {e}"))?;
    if check_config {
        println!("Configuration valid");
        return Ok(());
    }
    let log_level = match config.features.log_level.as_str() {
        "DISABLED" => "off",
        "WARNING" => "warn",
        "CRITICAL" => "error",
        other => other,
    };
    tracing_subscriber::fmt()
        .with_env_filter(log_level.to_lowercase())
        .init();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(config.server.timeout))
        .connect_timeout(Duration::from_secs(15))
        .build()?;
    let listener =
        tokio::net::TcpListener::bind((config.server.host.as_str(), config.server.port)).await?;
    tracing::info!(address = %listener.local_addr()?, "Toolify listening");
    let state = AppState {
        config: Arc::new(config),
        client,
        trigger: Arc::from(format!(
            "<Function_{}_Start/>",
            &Uuid::new_v4().simple().to_string()[..12]
        )),
        tokens: Arc::new(usage::TokenCounter::new()?),
    };
    let app = Router::new()
        .route("/", get(health))
        .route("/healthz", get(health))
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat))
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .with_state(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}
async fn shutdown() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
