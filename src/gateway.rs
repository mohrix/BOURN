use crate::memory::estimate_history_tokens;
use crate::prompt::{tool_declarations, SYSTEM_PROMPT};
use crate::tools::ToolCall;
use crate::ui::{CORAL, DIM, RST};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[derive(Deserialize, Debug)]
struct NativeGatewayResponse {
    ok: bool,
    model: Option<String>,
    #[serde(default)]
    usage_tokens: Option<usize>,
    #[serde(default)]
    thought: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
    #[serde(default)]
    raw_parts: Vec<Value>,
    error: Option<String>,
}

pub struct GatewayTurn {
    pub model: String,
    pub usage_tokens: usize,
    pub thought: Option<String>,
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub raw_parts: Vec<Value>,
}

#[allow(dead_code)]
pub async fn ask_server_gateway(
    client: &Client,
    api_url: &str,
    server_token: &str,
    model_override: Option<&str>,
    history: &[Value],
) -> Result<GatewayTurn, Box<dyn std::error::Error + Send + Sync>> {
    ask_server_gateway_custom(
        client,
        api_url,
        server_token,
        model_override,
        history,
        SYSTEM_PROMPT,
        tool_declarations(),
    )
    .await
}

pub async fn ask_server_gateway_custom(
    client: &Client,
    api_url: &str,
    server_token: &str,
    model_override: Option<&str>,
    history: &[Value],
    system_prompt: &str,
    tools: Value,
) -> Result<GatewayTurn, Box<dyn std::error::Error + Send + Sync>> {
    let mut body = json!({
        "system_prompt": system_prompt,
        "tools": tools,
        "history": history
    });
    if let Some(m) = model_override {
        if !m.trim().is_empty() {
            body["model"] = Value::String(m.trim().to_string());
        }
    }

    let mut last_err = String::new();
    for attempt in 0..4 {
        let mut wait_ms = 700 * (attempt + 1) as u64;
        match client
            .post(api_url)
            .bearer_auth(server_token)
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let raw_text = resp.text().await.unwrap_or_default();
                if let Ok(gw) = serde_json::from_str::<NativeGatewayResponse>(&raw_text) {
                    if status.is_success() && gw.ok {
                        let used_model = gw.model.unwrap_or_else(|| "BOURN Core".to_string());
                        let used_tok = gw
                            .usage_tokens
                            .unwrap_or_else(|| estimate_history_tokens(history));
                        let text = gw.text.unwrap_or_default();
                        let mut raw_parts = gw.raw_parts;
                        if raw_parts.is_empty() {
                            if !text.trim().is_empty() {
                                raw_parts.push(json!({"text": text}));
                            }
                            for tc in &gw.tool_calls {
                                let args_obj = if tc.args.is_object() {
                                    tc.args.clone()
                                } else {
                                    json!({})
                                };
                                raw_parts.push(json!({
                                    "functionCall": {
                                        "name": tc.name,
                                        "args": args_obj
                                    }
                                }));
                            }
                        } else {
                            for p in raw_parts.iter_mut() {
                                if let Some(fc) = p.get_mut("functionCall") {
                                    if !fc.get("args").map(|a| a.is_object()).unwrap_or(false) {
                                        fc["args"] = json!({});
                                    }
                                }
                            }
                        }
                        return Ok(GatewayTurn {
                            model: used_model,
                            usage_tokens: used_tok,
                            thought: gw.thought,
                            text,
                            tool_calls: gw.tool_calls,
                            raw_parts,
                        });
                    }
                    last_err = gw
                        .error
                        .unwrap_or_else(|| format!("Server HTTP error {}", status));
                    if status.as_u16() == 429 {
                        wait_ms = parse_retry_after_ms(&last_err)
                            .unwrap_or_else(|| 10_000 * (attempt + 1) as u64);
                    } else if status.is_client_error() {
                        return Err(last_err.into());
                    }
                } else {
                    let preview: String = raw_text.chars().take(160).collect();
                    last_err = format!("Invalid response (HTTP {}): {}", status, preview);
                }
            }
            Err(e) => {
                last_err = format!("Failed to connect to gateway: {}", e);
            }
        }
        if attempt < 3 {
            tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
        }
    }
    Err(last_err.into())
}

fn parse_retry_after_ms(err: &str) -> Option<u64> {
    let lower = err.to_ascii_lowercase();
    let idx = lower.find("retry in ")?;
    let rest = &lower[idx + 9..];
    let num: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let secs: f64 = num.parse().ok()?;
    let ms = ((secs + 1.5).clamp(2.0, 35.0) * 1000.0) as u64;
    Some(ms)
}

struct SpinnerGuard(Arc<AtomicBool>);

impl Drop for SpinnerGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
        if io::stdout().is_terminal() {
            print!("\r\x1b[2K");
            let _ = io::stdout().flush();
        }
    }
}

#[allow(dead_code)]
pub async fn ask_with_spinner(
    client: &Client,
    api_url: &str,
    server_token: &str,
    model_override: Option<&str>,
    history: &[Value],
    label: &str,
) -> Result<GatewayTurn, Box<dyn std::error::Error + Send + Sync>> {
    ask_with_spinner_tools(
        client,
        api_url,
        server_token,
        model_override,
        history,
        label,
        tool_declarations(),
    )
    .await
}

pub async fn ask_with_spinner_tools(
    client: &Client,
    api_url: &str,
    server_token: &str,
    model_override: Option<&str>,
    history: &[Value],
    label: &str,
    tools: Value,
) -> Result<GatewayTurn, Box<dyn std::error::Error + Send + Sync>> {
    let running = Arc::new(AtomicBool::new(true));
    let _guard = SpinnerGuard(running.clone());
    let flag = running.clone();
    let is_tty = io::stdout().is_terminal();
    let msg = label.to_string();

    let handle = tokio::spawn(async move {
        if !is_tty {
            return;
        }
        let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let t0 = Instant::now();
        let mut idx = 0usize;
        while flag.load(Ordering::Relaxed) {
            let secs = t0.elapsed().as_secs_f32();
            print!(
                "\r\x1b[2K  {}{}{} {}{}{} {}({:.1}s){}",
                CORAL,
                frames[idx % frames.len()],
                RST,
                DIM,
                msg,
                RST,
                DIM,
                secs,
                RST
            );
            let _ = io::stdout().flush();
            idx += 1;
            tokio::time::sleep(std::time::Duration::from_millis(90)).await;
        }
        print!("\r\x1b[2K");
        let _ = io::stdout().flush();
    });

    let res = ask_server_gateway_custom(
        client,
        api_url,
        server_token,
        model_override,
        history,
        SYSTEM_PROMPT,
        tools,
    )
    .await;
    running.store(false, Ordering::Relaxed);
    let _ = handle.await;
    res
}

// ------------------------------------------------------------------
// Direct provider connection — any OpenAI-compatible endpoint
// ------------------------------------------------------------------

#[derive(Deserialize, Debug)]
struct OpenAiChoice {
    #[serde(default)]
    message: Option<Value>,
}

#[derive(Deserialize, Debug)]
struct OpenAiResponse {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    error: Option<Value>,
}

/// Convert Gemini-style tool declarations to OpenAI function-tool format.
fn gemini_tools_to_openai(tools: &Value) -> Value {
    let mut out = Vec::new();
    if let Some(arr) = tools.as_array() {
        for d in arr {
            let name = d.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            out.push(json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": d.get("description").and_then(|v| v.as_str()).unwrap_or(""),
                    "parameters": d.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}}))
                }
            }));
        }
    }
    Value::Array(out)
}

/// Ask any OpenAI-compatible /chat/completions endpoint directly.
/// Base URL may be given with or without /v1; /chat/completions is appended.
pub async fn ask_direct_provider(
    client: &Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    history: &[Value],
    system_prompt: &str,
    tools: &Value,
) -> Result<GatewayTurn, Box<dyn std::error::Error + Send + Sync>> {
    let base = base_url.trim().trim_end_matches('/');
    let url = if base.ends_with("/chat/completions") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{}/chat/completions", base)
    } else {
        format!("{}/v1/chat/completions", base)
    };

    // Convert history: Gemini parts format -> OpenAI messages format
    let mut messages: Vec<Value> = vec![json!({"role": "system", "content": system_prompt})];
    for m in history {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
        let role = if role == "model" { "assistant" } else { role };
        if let Some(parts) = m.get("parts").and_then(|p| p.as_array()) {
            for part in parts {
                if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                    messages.push(json!({"role": role, "content": text}));
                } else if let Some(fc) = part.get("functionCall") {
                    let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                    messages.push(json!({
                        "role": "assistant",
                        "tool_calls": [{
                            "id": format!("call_{}", fc.get("name").and_then(|n| n.as_str()).unwrap_or("fn")),
                            "type": "function",
                            "function": {
                                "name": fc.get("name").and_then(|n| n.as_str()).unwrap_or(""),
                                "arguments": serde_json::to_string(&args).unwrap_or_default()
                            }
                        }]
                    }));
                } else if let Some(fr) = part.get("functionResponse") {
                    let body = fr.get("response").cloned().unwrap_or_else(|| json!({}));
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": format!("call_{}", fr.get("name").and_then(|n| n.as_str()).unwrap_or("fn")),
                        "content": serde_json::to_string(&body).unwrap_or_default()
                    }));
                }
            }
        }
    }

    let mut body = json!({
        "model": model,
        "messages": messages,
        "tools": gemini_tools_to_openai(tools),
    });

    let mut last_err = String::new();
    for attempt in 0..4u32 {
        let wait = 700u64 * u64::from(attempt + 1);
        match client
            .post(&url)
            .bearer_auth(api_key.trim())
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let raw = resp.text().await.unwrap_or_default();
                match serde_json::from_str::<OpenAiResponse>(&raw) {
                    Ok(parsed) if status.is_success() && parsed.error.is_none() => {
                        let msg = parsed
                            .choices
                            .first()
                            .and_then(|c| c.message.clone())
                            .unwrap_or_else(|| json!({}));
                        let text = msg
                            .get("content")
                            .and_then(|c| c.as_str())
                            .unwrap_or("")
                            .to_string();
                        let mut tool_calls = Vec::new();
                        if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                            for tc in tcs {
                                let fname = tc
                                    .get("function")
                                    .and_then(|f| f.get("name"))
                                    .and_then(|n| n.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let args_str = tc
                                    .get("function")
                                    .and_then(|f| f.get("arguments"))
                                    .and_then(|a| a.as_str())
                                    .unwrap_or("{}");
                                let args: Value =
                                    serde_json::from_str(args_str).unwrap_or_else(|_| json!({}));
                                tool_calls.push(ToolCall { name: fname, args });
                            }
                        }
                        // Estimate tokens from history size
                        let usage = estimate_history_tokens(history) + text.len() / 4;
                        return Ok(GatewayTurn {
                            model: parsed
                                .model
                                .unwrap_or_else(|| model.to_string()),
                            usage_tokens: usage,
                            thought: None,
                            text,
                            tool_calls,
                            raw_parts: Vec::new(),
                        });
                    }
                    Ok(parsed) => {
                        last_err = parsed
                            .error
                            .map(|e| {
                                e.get("message")
                                    .and_then(|m| m.as_str())
                                    .unwrap_or("provider error")
                                    .to_string()
                            })
                            .unwrap_or_else(|| format!("HTTP {}", status));
                    }
                    Err(_) => {
                        last_err = format!("HTTP {} — استجابة غير مفهومة من المزود", status);
                    }
                }
            }
            Err(e) => {
                last_err = format!("{}", e);
            }
        }
        if attempt < 3 {
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
        }
    }
    Err(format!("فشل الاتصال المباشر بالمزود بعد 4 محاولات: {}", last_err).into())
}

