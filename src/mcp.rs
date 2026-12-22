use futures::future::join_all;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::memory::{bourn_home_dir, write_atomic};

pub const MAX_DIRECT_MCP_TOOLS: usize = 24;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct McpServerSpec {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub allowed_paths: Vec<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct McpConfigFile {
    #[serde(default, rename = "mcpServers")]
    pub mcp_servers: BTreeMap<String, McpServerSpec>,
}

#[derive(Debug, Clone)]
pub struct McpToolInfo {
    #[allow(dead_code)]
    pub server: String,
    pub tool_name: String,
    pub exposed_name: String,
    pub description: String,
    pub input_schema: Value,
}

enum TransportConn {
    Stdio {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
        stderr_tail: Arc<Mutex<Vec<String>>>,
    },
    Http {
        client: Client,
        url: String,
        headers: HashMap<String, String>,
        session_id: Option<String>,
    },
}

struct ConnectedServer {
    spec: McpServerSpec,
    transport: Mutex<TransportConn>,
    tools: Vec<McpToolInfo>,
    next_id: AtomicU64,
    server_info: String,
}

pub struct McpManager {
    configs: Mutex<BTreeMap<String, McpServerSpec>>,
    active: Mutex<BTreeMap<String, Arc<ConnectedServer>>>,
    errors: Mutex<BTreeMap<String, String>>,
    exposed_map: Mutex<HashMap<String, (String, String)>>,
    initialized_cwd: Mutex<Option<String>>,
}

static GLOBAL_MCP: OnceLock<Arc<McpManager>> = OnceLock::new();

pub fn global_mcp() -> Arc<McpManager> {
    GLOBAL_MCP
        .get_or_init(|| {
            Arc::new(McpManager {
                configs: Mutex::new(BTreeMap::new()),
                active: Mutex::new(BTreeMap::new()),
                errors: Mutex::new(BTreeMap::new()),
                exposed_map: Mutex::new(HashMap::new()),
                initialized_cwd: Mutex::new(None),
            })
        })
        .clone()
}

pub fn global_mcp_config_path() -> PathBuf {
    bourn_home_dir().join("mcp_servers.json")
}

pub fn expand_placeholders(raw: &str, cwd: &str) -> String {
    let mut out = raw.replace("{cwd}", cwd);
    let mut result = String::with_capacity(out.len());
    let bytes = out.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 2 < bytes.len() && bytes[i] == b'$' && bytes[i + 1] == b'{' {
            if let Some(end_rel) = out[i + 2..].find('}') {
                let var_name = &out[i + 2..i + 2 + end_rel];
                let val = env::var(var_name).unwrap_or_default();
                result.push_str(&val);
                i += 2 + end_rel + 1;
                continue;
            }
        }
        let ch = out[i..].chars().next().unwrap();
        result.push(ch);
        i += ch.len_utf8();
    }
    out = result;
    out
}

pub fn load_merged_mcp_configs(cwd: &str) -> BTreeMap<String, McpServerSpec> {
    let mut merged = BTreeMap::new();
    let paths = [
        global_mcp_config_path(),
        Path::new(cwd).join(".bourn").join("mcp_servers.json"),
    ];
    for p in paths {
        if p.is_file() {
            if let Ok(raw) = fs::read_to_string(&p) {
                if let Ok(parsed) = serde_json::from_str::<McpConfigFile>(&raw) {
                    for (name, spec) in parsed.mcp_servers {
                        merged.insert(name, spec);
                    }
                }
            }
        }
    }
    merged
}

pub fn save_global_mcp_server(name: &str, spec: &McpServerSpec) -> Result<(), String> {
    let path = global_mcp_config_path();
    let mut cfg = if path.is_file() {
        fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<McpConfigFile>(&s).ok())
            .unwrap_or_default()
    } else {
        McpConfigFile::default()
    };
    cfg.mcp_servers.insert(name.to_string(), spec.clone());
    let pretty = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    write_atomic(&path, &format!("{}\n", pretty))
        .map_err(|e| format!("فشل حفظ {}: {}", path.display(), e))
}

fn sanitize_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

pub fn make_exposed_tool_name(server: &str, tool: &str) -> String {
    let full = format!("mcp__{}__{}", sanitize_ident(server), sanitize_ident(tool));
    if full.len() <= 64 {
        full
    } else {
        full.chars().take(64).collect()
    }
}

pub fn sanitize_gemini_schema(schema: &Value) -> Value {
    let Some(obj) = schema.as_object() else {
        return json!({ "type": "OBJECT", "properties": {} });
    };

    let mut clean = Map::new();

    if let Some(t) = obj.get("type") {
        let mapped = match t {
            Value::String(s) => match s.to_ascii_lowercase().as_str() {
                "object" => "OBJECT",
                "string" => "STRING",
                "integer" => "INTEGER",
                "number" => "NUMBER",
                "boolean" => "BOOLEAN",
                "array" => "ARRAY",
                _ => "STRING",
            },
            Value::Array(arr) => {
                let first = arr
                    .iter()
                    .filter_map(|v| v.as_str())
                    .find(|s| !s.eq_ignore_ascii_case("null"))
                    .unwrap_or("string");
                match first.to_ascii_lowercase().as_str() {
                    "object" => "OBJECT",
                    "string" => "STRING",
                    "integer" => "INTEGER",
                    "number" => "NUMBER",
                    "boolean" => "BOOLEAN",
                    "array" => "ARRAY",
                    _ => "STRING",
                }
            }
            _ => "OBJECT",
        };
        clean.insert("type".to_string(), Value::String(mapped.to_string()));
    } else if obj.contains_key("properties") {
        clean.insert("type".to_string(), Value::String("OBJECT".to_string()));
    } else {
        clean.insert("type".to_string(), Value::String("STRING".to_string()));
    }

    if let Some(Value::String(desc)) = obj.get("description") {
        let trimmed: String = desc.chars().take(240).collect();
        clean.insert("description".to_string(), Value::String(trimmed));
    }

    if let Some(Value::Array(en)) = obj.get("enum") {
        let strs: Vec<Value> = en
            .iter()
            .filter_map(|v| v.as_str().map(|s| Value::String(s.to_string())))
            .collect();
        if !strs.is_empty() && clean.get("type").and_then(|v| v.as_str()) == Some("STRING") {
            clean.insert("enum".to_string(), Value::Array(strs));
        }
    }

    if clean.get("type").and_then(|v| v.as_str()) == Some("OBJECT") {
        let mut props_clean = Map::new();
        if let Some(Value::Object(props)) = obj.get("properties") {
            for (k, v) in props {
                props_clean.insert(k.clone(), sanitize_gemini_schema(v));
            }
        }
        if !props_clean.is_empty() {
            clean.insert("properties".to_string(), Value::Object(props_clean));
        }
        if let Some(Value::Array(req)) = obj.get("required") {
            let valid_req: Vec<Value> = req
                .iter()
                .filter_map(|v| {
                    let s = v.as_str()?;
                    if clean
                        .get("properties")
                        .and_then(|p| p.as_object())
                        .map(|m| m.contains_key(s))
                        .unwrap_or(false)
                    {
                        Some(Value::String(s.to_string()))
                    } else {
                        None
                    }
                })
                .collect();
            if !valid_req.is_empty() {
                clean.insert("required".to_string(), Value::Array(valid_req));
            }
        }
    } else if clean.get("type").and_then(|v| v.as_str()) == Some("ARRAY") {
        if let Some(items) = obj.get("items") {
            clean.insert("items".to_string(), sanitize_gemini_schema(items));
        } else {
            clean.insert("items".to_string(), json!({"type": "STRING"}));
        }
    }

    Value::Object(clean)
}

pub fn is_readonly_mcp_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    let base = lower.rsplit("__").next().unwrap_or(&lower);
    base.starts_with("read")
        || base.starts_with("get")
        || base.starts_with("list")
        || base.starts_with("search")
        || base.starts_with("find")
        || base.starts_with("query")
        || base.starts_with("fetch")
        || base.starts_with("describe")
        || base.starts_with("inspect")
        || base.starts_with("show")
        || base.starts_with("resolve")
        || base.starts_with("sequentialthinking")
        || base == "git_status"
        || base == "git_diff"
        || base == "git_log"
        || base == "git_show"
        || base == "directory_tree"
        || base == "open_nodes"
}

fn parse_sse_or_json(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("استجابة فارغة من خادم MCP HTTP".to_string());
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Ok(v);
    }
    let mut last_json: Option<Value> = None;
    for line in trimmed.lines() {
        let l = line.trim();
        if let Some(data) = l.strip_prefix("data:") {
            let d = data.trim();
            if d.is_empty() || d == "[DONE]" {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(d) {
                last_json = Some(v);
            }
        }
    }
    last_json.ok_or_else(|| {
        let preview: String = trimmed.chars().take(180).collect();
        format!("تعذر تحليل استجابة MCP HTTP/SSE: {}", preview)
    })
}

impl ConnectedServer {
    async fn rpc_call(&self, method: &str, params: Value, timeout_secs: u64) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let mut transport = self.transport.lock().await;
        match &mut *transport {
            TransportConn::Stdio {
                stdin,
                stdout,
                stderr_tail,
                ..
            } => {
                let mut line_out = serde_json::to_string(&req).map_err(|e| e.to_string())?;
                line_out.push('\n');
                stdin
                    .write_all(line_out.as_bytes())
                    .await
                    .map_err(|e| format!("فشل الكتابة إلى خادم MCP (Stdio): {}", e))?;
                stdin
                    .flush()
                    .await
                    .map_err(|e| format!("فشل flush إلى خادم MCP: {}", e))?;

                let fut = async {
                    let mut buf = String::new();
                    loop {
                        buf.clear();
                        let n = stdout
                            .read_line(&mut buf)
                            .await
                            .map_err(|e| format!("فشل القراءة من خادم MCP: {}", e))?;
                        if n == 0 {
                            let err_ctx = {
                                let tail = stderr_tail.lock().await;
                                if tail.is_empty() {
                                    String::new()
                                } else {
                                    format!(" | stderr: {}", tail.join(" ; "))
                                }
                            };
                            return Err(format!("أُغلق خادم MCP غير متوقعاً{}", err_ctx));
                        }
                        let trimmed = buf.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        let resp_id = msg.get("id").and_then(|v| v.as_u64());
                        if resp_id == Some(id) {
                            if let Some(err) = msg.get("error") {
                                return Err(format!("خطأ MCP RPC: {}", err));
                            }
                            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                        }
                    }
                };

                tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
                    .await
                    .map_err(|_| format!("انتهت مهلة استجابة MCP ({}s) للأمر {}", timeout_secs, method))?
            }
            TransportConn::Http {
                client,
                url,
                headers,
                session_id,
            } => {
                let mut rb = client
                    .post(url.as_str())
                    .timeout(Duration::from_secs(timeout_secs))
                    .header("Accept", "application/json, text/event-stream")
                    .header("Content-Type", "application/json");
                if let Some(sid) = session_id.as_ref() {
                    rb = rb.header("Mcp-Session-Id", sid.as_str());
                }
                for (k, v) in headers.iter() {
                    rb = rb.header(k.as_str(), v.as_str());
                }
                let resp = rb
                    .json(&req)
                    .send()
                    .await
                    .map_err(|e| format!("فشل اتصال MCP HTTP: {}", e))?;
                if let Some(new_sid) = resp
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|h| h.to_str().ok())
                {
                    *session_id = Some(new_sid.to_string());
                }
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    let preview: String = body.chars().take(200).collect();
                    return Err(format!("MCP HTTP {}: {}", status, preview));
                }
                let msg = parse_sse_or_json(&body)?;
                if let Some(err) = msg.get("error") {
                    return Err(format!("خطأ MCP HTTP RPC: {}", err));
                }
                Ok(msg.get("result").cloned().unwrap_or(Value::Null))
            }
        }
    }

    async fn rpc_notify(&self, method: &str, params: Value) -> Result<(), String> {
        let note = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut transport = self.transport.lock().await;
        match &mut *transport {
            TransportConn::Stdio { stdin, .. } => {
                let mut line = serde_json::to_string(&note).map_err(|e| e.to_string())?;
                line.push('\n');
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                let _ = stdin.flush().await;
                Ok(())
            }
            TransportConn::Http {
                client,
                url,
                headers,
                session_id,
            } => {
                let mut rb = client
                    .post(url.as_str())
                    .timeout(Duration::from_secs(10))
                    .header("Accept", "application/json, text/event-stream")
                    .header("Content-Type", "application/json");
                if let Some(sid) = session_id.as_ref() {
                    rb = rb.header("Mcp-Session-Id", sid.as_str());
                }
                for (k, v) in headers.iter() {
                    rb = rb.header(k.as_str(), v.as_str());
                }
                let _ = rb.json(&note).send().await;
                Ok(())
            }
        }
    }

    async fn is_alive(&self) -> bool {
        let mut transport = self.transport.lock().await;
        match &mut *transport {
            TransportConn::Stdio { child, .. } => match child.try_wait() {
                Ok(None) => true,
                _ => false,
            },
            TransportConn::Http { .. } => true,
        }
    }
}

async fn connect_single_server(
    name: &str,
    spec: &McpServerSpec,
    cwd: &str,
) -> Result<ConnectedServer, String> {
    let transport = if let Some(ref url_raw) = spec.url {
        let url = expand_placeholders(url_raw, cwd);
        let mut hdrs = HashMap::new();
        for (k, v) in &spec.headers {
            hdrs.insert(k.clone(), expand_placeholders(v, cwd));
        }
        let client = Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| e.to_string())?;
        TransportConn::Http {
            client,
            url,
            headers: hdrs,
            session_id: None,
        }
    } else if let Some(ref cmd_raw) = spec.command {
        let cmd_str = expand_placeholders(cmd_raw, cwd);
        let mut cmd = Command::new(&cmd_str);
        for a in &spec.args {
            cmd.arg(expand_placeholders(a, cwd));
        }
        let work_dir = spec
            .cwd
            .as_deref()
            .map(|c| expand_placeholders(c, cwd))
            .unwrap_or_else(|| cwd.to_string());
        if Path::new(&work_dir).is_dir() {
            cmd.current_dir(&work_dir);
        }
        for (k, v) in &spec.env {
            cmd.env(k, expand_placeholders(v, cwd));
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("فشل تشغيل أمر MCP '{}': {}", cmd_str, e))?;
        let stdin = child.stdin.take().ok_or("فشل فتح stdin لخادم MCP")?;
        let stdout = child.stdout.take().ok_or("فشل فتح stdout لخادم MCP")?;
        let stderr_tail = Arc::new(Mutex::new(Vec::new()));
        if let Some(stderr) = child.stderr.take() {
            let tail_clone = stderr_tail.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let t = line.trim().to_string();
                    if !t.is_empty() {
                        let mut guard = tail_clone.lock().await;
                        if guard.len() >= 20 {
                            guard.remove(0);
                        }
                        guard.push(t);
                    }
                    line.clear();
                }
            });
        }
        TransportConn::Stdio {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            stderr_tail,
        }
    } else {
        return Err(format!("خادم MCP '{}' لا يحتوي على command أو url", name));
    };

    let mut conn = ConnectedServer {
        spec: spec.clone(),
        transport: Mutex::new(transport),
        tools: Vec::new(),
        next_id: AtomicU64::new(1),
        server_info: String::new(),
    };

    let init_res = conn
        .rpc_call(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "roots": { "listChanged": false }
                },
                "clientInfo": {
                    "name": "bourn",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
            35,
        )
        .await?;

    let s_name = init_res["serverInfo"]["name"]
        .as_str()
        .unwrap_or(name)
        .to_string();
    let s_ver = init_res["serverInfo"]["version"].as_str().unwrap_or("");
    conn.server_info = if s_ver.is_empty() {
        s_name
    } else {
        format!("{} v{}", s_name, s_ver)
    };

    let _ = conn.rpc_notify("notifications/initialized", json!({})).await;

    let mut all_tools = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..8 {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let list_res = conn.rpc_call("tools/list", params, 25).await?;
        if let Some(arr) = list_res.get("tools").and_then(|v| v.as_array()) {
            for t in arr {
                let Some(tname) = t.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let desc = t
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("أداة MCP خارجية")
                    .to_string();
                let schema = t
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                all_tools.push(McpToolInfo {
                    server: name.to_string(),
                    tool_name: tname.to_string(),
                    exposed_name: make_exposed_tool_name(name, tname),
                    description: desc,
                    input_schema: schema,
                });
            }
        }
        cursor = list_res
            .get("nextCursor")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        if cursor.is_none() {
            break;
        }
    }
    conn.tools = all_tools;
    Ok(conn)
}

fn format_mcp_call_result(res: &Value) -> String {
    let is_err = res.get("isError").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut parts: Vec<String> = Vec::new();
    if let Some(content) = res.get("content").and_then(|v| v.as_array()) {
        for item in content {
            let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("text");
            match kind {
                "text" => {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        parts.push(t.to_string());
                    }
                }
                "resource" => {
                    let uri = item["resource"]["uri"].as_str().unwrap_or("");
                    let txt = item["resource"]["text"].as_str().unwrap_or("");
                    parts.push(format!("[Resource {}]\n{}", uri, txt));
                }
                "image" => {
                    let mime = item.get("mimeType").and_then(|v| v.as_str()).unwrap_or("image");
                    parts.push(format!("[Image output: {}]", mime));
                }
                _ => parts.push(item.to_string()),
            }
        }
    } else if let Some(sc) = res.get("structuredContent") {
        parts.push(serde_json::to_string_pretty(sc).unwrap_or_else(|_| sc.to_string()));
    } else {
        parts.push(serde_json::to_string_pretty(res).unwrap_or_else(|_| res.to_string()));
    }
    let out = parts.join("\n");
    if is_err && !out.starts_with("فشل") && !out.starts_with("تعذر") {
        format!("فشل تنفيذ أداة MCP: {}", out)
    } else if out.is_empty() {
        "تم تنفيذ أداة MCP بنجاح (بدون مخرجات نصية).".to_string()
    } else {
        out
    }
}

impl McpManager {
    pub async fn ensure_initialized(&self, cwd: &str) {
        {
            let guard = self.initialized_cwd.lock().await;
            if guard.as_deref() == Some(cwd) {
                return;
            }
        }
        self.reload_all(cwd).await;
    }

    pub async fn reload_all(&self, cwd: &str) {
        let cfgs = load_merged_mcp_configs(cwd);
        {
            let mut g = self.configs.lock().await;
            *g = cfgs.clone();
        }
        {
            let mut act = self.active.lock().await;
            act.clear();
        }
        {
            let mut errs = self.errors.lock().await;
            errs.clear();
        }
        {
            let mut g = self.initialized_cwd.lock().await;
            *g = Some(cwd.to_string());
        }

        let enabled_entries: Vec<(String, McpServerSpec)> = cfgs
            .into_iter()
            .filter(|(_, spec)| spec.enabled)
            .collect();

        if !enabled_entries.is_empty() {
            let futs = enabled_entries.into_iter().map(|(name, spec)| {
                let cwd_own = cwd.to_string();
                async move {
                    let res = connect_single_server(&name, &spec, &cwd_own).await;
                    (name, res)
                }
            });
            let results = join_all(futs).await;
            let mut act = self.active.lock().await;
            let mut errs = self.errors.lock().await;
            for (name, res) in results {
                match res {
                    Ok(conn) => {
                        act.insert(name, Arc::new(conn));
                    }
                    Err(e) => {
                        errs.insert(name, e);
                    }
                }
            }
        }
        self.rebuild_exposed_map().await;
    }

    async fn rebuild_exposed_map(&self) {
        let act = self.active.lock().await;
        let mut map = self.exposed_map.lock().await;
        map.clear();
        for (srv, conn) in act.iter() {
            for t in &conn.tools {
                map.insert(t.exposed_name.clone(), (srv.clone(), t.tool_name.clone()));
            }
        }
    }

    pub async fn enable_server(&self, cwd: &str, name: &str, persist: bool) -> Result<String, String> {
        self.ensure_initialized(cwd).await;
        let spec = {
            let mut cfgs = self.configs.lock().await;
            let s = cfgs
                .get_mut(name)
                .ok_or_else(|| format!("لا يوجد خادم MCP بالاسم '{}' في الإعدادات.", name))?;
            s.enabled = true;
            s.clone()
        };
        if persist {
            save_global_mcp_server(name, &spec)?;
        }
        let conn = connect_single_server(name, &spec, cwd).await?;
        let count = conn.tools.len();
        let info = conn.server_info.clone();
        let tool_names: Vec<String> = conn.tools.iter().map(|t| t.tool_name.clone()).collect();
        {
            let mut act = self.active.lock().await;
            act.insert(name.to_string(), Arc::new(conn));
        }
        {
            let mut errs = self.errors.lock().await;
            errs.remove(name);
        }
        self.rebuild_exposed_map().await;
        Ok(format!(
            "تم تفعيل خادم MCP '{}' ({}) — {} أداة جاهزة: {}",
            name,
            info,
            count,
            tool_names.join(", ")
        ))
    }

    pub async fn disable_server(&self, cwd: &str, name: &str, persist: bool) -> Result<String, String> {
        self.ensure_initialized(cwd).await;
        let spec_opt = {
            let mut cfgs = self.configs.lock().await;
            if let Some(s) = cfgs.get_mut(name) {
                s.enabled = false;
                Some(s.clone())
            } else {
                None
            }
        };
        let Some(spec) = spec_opt else {
            return Err(format!("لا يوجد خادم MCP بالاسم '{}'.", name));
        };
        if persist {
            save_global_mcp_server(name, &spec)?;
        }
        {
            let mut act = self.active.lock().await;
            act.remove(name);
        }
        self.rebuild_exposed_map().await;
        Ok(format!("تم تعطيل خادم MCP '{}'.", name))
    }

    pub async fn add_and_connect_server(
        &self,
        cwd: &str,
        name: &str,
        spec: McpServerSpec,
    ) -> Result<String, String> {
        self.ensure_initialized(cwd).await;
        save_global_mcp_server(name, &spec)?;
        {
            let mut cfgs = self.configs.lock().await;
            cfgs.insert(name.to_string(), spec.clone());
        }
        if spec.enabled {
            self.enable_server(cwd, name, false).await
        } else {
            Ok(format!("تم حفظ خادم MCP '{}' (غير مفعّل افتراضياً).", name))
        }
    }

    pub async fn active_function_declarations(&self, cwd: &str) -> Vec<Value> {
        self.ensure_initialized(cwd).await;
        let act = self.active.lock().await;
        let mut out = Vec::new();
        for (srv, conn) in act.iter() {
            for t in &conn.tools {
                if out.len() >= MAX_DIRECT_MCP_TOOLS {
                    break;
                }
                let desc_clean: String = t.description.chars().take(180).collect();
                out.push(json!({
                    "name": t.exposed_name,
                    "description": format!("[MCP:{}] {}", srv, desc_clean),
                    "parameters": sanitize_gemini_schema(&t.input_schema)
                }));
            }
        }
        out
    }

    pub async fn resolve_exposed(&self, exposed_name: &str) -> Option<(String, String)> {
        let map = self.exposed_map.lock().await;
        map.get(exposed_name).cloned()
    }

    pub async fn call_mcp_tool(
        &self,
        cwd: &str,
        server_name: &str,
        tool_name: &str,
        args: Value,
    ) -> String {
        self.ensure_initialized(cwd).await;
        let conn_opt = {
            let act = self.active.lock().await;
            act.get(server_name).cloned()
        };
        let conn = match conn_opt {
            Some(c) if c.is_alive().await => c,
            _ => {
                // Lazy auto-enable or reconnect if configured
                let spec_opt = {
                    let cfgs = self.configs.lock().await;
                    cfgs.get(server_name).cloned()
                };
                let Some(spec) = spec_opt else {
                    return format!("تعذر العثور على خادم MCP '{}'.", server_name);
                };
                match connect_single_server(server_name, &spec, cwd).await {
                    Ok(new_conn) => {
                        let arc = Arc::new(new_conn);
                        {
                            let mut act = self.active.lock().await;
                            act.insert(server_name.to_string(), arc.clone());
                        }
                        self.rebuild_exposed_map().await;
                        arc
                    }
                    Err(e) => {
                        return format!("تعذر تشغيل خادم MCP '{}': {}", server_name, e);
                    }
                }
            }
        };

        // Sandboxing guard if allowed_paths configured for filesystem/git
        if !conn.spec.allowed_paths.is_empty() {
            let allowed_resolved: Vec<PathBuf> = conn
                .spec
                .allowed_paths
                .iter()
                .map(|p| PathBuf::from(expand_placeholders(p, cwd)))
                .collect();
            for key in ["path", "file_path", "source", "destination", "repo_path"] {
                if let Some(p_str) = args.get(key).and_then(|v| v.as_str()) {
                    let candidate = Path::new(p_str);
                    if candidate.is_absolute()
                        && !allowed_resolved.iter().any(|base| candidate.starts_with(base))
                    {
                        return format!(
                            "رفض أمني (MCP Sandbox): المسار '{}' خارج نطاق المسارات المسموحة للخادم '{}'.",
                            p_str, server_name
                        );
                    }
                }
            }
        }

        let arguments = if args.is_object() { args } else { json!({}) };
        match conn
            .rpc_call(
                "tools/call",
                json!({
                    "name": tool_name,
                    "arguments": arguments
                }),
                60,
            )
            .await
        {
            Ok(res) => format_mcp_call_result(&res),
            Err(e) => format!("فشل استدعاء أداة MCP ({}/{}): {}", server_name, tool_name, e),
        }
    }

    pub async fn read_resource(&self, cwd: &str, server_name: &str, uri: &str) -> String {
        self.ensure_initialized(cwd).await;
        let conn = {
            let act = self.active.lock().await;
            act.get(server_name).cloned()
        };
        let Some(conn) = conn else {
            return format!("خادم MCP '{}' غير متصل حالياً.", server_name);
        };
        match conn
            .rpc_call("resources/read", json!({ "uri": uri }), 30)
            .await
        {
            Ok(res) => serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string()),
            Err(e) => format!("تعذر قراءة المورد '{}': {}", uri, e),
        }
    }

    pub async fn status_report(&self, cwd: &str) -> String {
        self.ensure_initialized(cwd).await;
        let cfgs = self.configs.lock().await;
        let act = self.active.lock().await;
        let errs = self.errors.lock().await;
        if cfgs.is_empty() {
            return format!(
                "لا توجد خوادم MCP معرفة بعد في {}",
                global_mcp_config_path().display()
            );
        }
        let mut lines = vec![format!("خوادم MCP ({} معرّف | {} نشط):", cfgs.len(), act.len())];
        for (name, spec) in cfgs.iter() {
            let cat = spec.category.as_deref().unwrap_or("general");
            let desc = spec.description.as_deref().unwrap_or("");
            if let Some(conn) = act.get(name) {
                lines.push(format!(
                    "  • {} [نشط • {} أداة • {}] — {}{}",
                    name,
                    conn.tools.len(),
                    conn.server_info,
                    cat,
                    if desc.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", desc)
                    }
                ));
            } else if let Some(err) = errs.get(name) {
                lines.push(format!("  • {} [خطأ اتصال • {}] — {}", name, cat, err));
            } else {
                lines.push(format!(
                    "  • {} [جاهز عند الطلب / معطّل • {}]{}",
                    name,
                    cat,
                    if desc.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", desc)
                    }
                ));
            }
        }
        lines.join("\n")
    }

    pub async fn list_tools_report(&self, cwd: &str, filter_server: Option<&str>) -> String {
        self.ensure_initialized(cwd).await;
        let act = self.active.lock().await;
        let mut lines = Vec::new();
        for (srv, conn) in act.iter() {
            if let Some(f) = filter_server {
                if !f.is_empty() && srv != f {
                    continue;
                }
            }
            lines.push(format!("### {} ({} أداة):", srv, conn.tools.len()));
            for t in &conn.tools {
                let d: String = t.description.chars().take(100).collect();
                lines.push(format!("  - {} (اسم الوكيل: {}): {}", t.tool_name, t.exposed_name, d));
            }
        }
        if lines.is_empty() {
            "لا توجد أدوات MCP نشطة حالياً (استخدم enable_server لتفعيل خادم).".to_string()
        } else {
            lines.join("\n")
        }
    }

    #[allow(dead_code)]
    pub async fn compact_bootstrap_summary(&self, cwd: &str) -> String {
        self.ensure_initialized(cwd).await;
        let cfgs = self.configs.lock().await;
        let act = self.active.lock().await;
        if cfgs.is_empty() {
            return String::new();
        }
        let active_list: Vec<String> = act
            .iter()
            .map(|(k, c)| format!("{} ({} أدوات)", k, c.tools.len()))
            .collect();
        let standby_list: Vec<String> = cfgs
            .iter()
            .filter(|(k, _)| !act.contains_key(*k))
            .map(|(k, s)| {
                let cat = s.category.as_deref().unwrap_or("mcp");
                format!("{} [{}]", k, cat)
            })
            .collect();
        format!(
            "بروتوكول MCP (التوجيه الديناميكي):\n- الخوادم النشطة الآن: {}\n- الخوادم الجاهزة عند الطلب (فعّلها عبر mcp_manage): {}",
            if active_list.is_empty() {
                "لا شيء".to_string()
            } else {
                active_list.join(", ")
            },
            if standby_list.is_empty() {
                "لا شيء".to_string()
            } else {
                standby_list.join(", ")
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_gemini_schema() {
        let raw = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": { "type": ["string", "null"], "description": "target path" },
                "tags": { "type": "array", "items": { "type": "string" } }
            },
            "required": ["path", "nonexistent"]
        });
        let clean = sanitize_gemini_schema(&raw);
        assert_eq!(clean["type"], "OBJECT");
        assert!(clean.get("$schema").is_none());
        assert!(clean.get("additionalProperties").is_none());
        assert_eq!(clean["properties"]["path"]["type"], "STRING");
        assert_eq!(clean["properties"]["tags"]["type"], "ARRAY");
        assert_eq!(clean["properties"]["tags"]["items"]["type"], "STRING");
        assert_eq!(clean["required"], json!(["path"]));
    }

    #[test]
    fn test_expand_placeholders() {
        let s = expand_placeholders("{cwd}/data", "/workspace/project");
        assert_eq!(s, "/workspace/project/data");
    }

    #[tokio::test]
    async fn test_stdio_mcp_roundtrip() {
        let py_script = r#"import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    req = json.loads(line)
    rid = req.get("id")
    m = req.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":"2024-11-05","serverInfo":{"name":"test-mcp","version":"1.0"},"capabilities":{}}}), flush=True)
    elif m == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"tools":[{"name":"echo_msg","description":"echoes text","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}},"required":["msg"]}}]}}), flush=True)
    elif m == "tools/call":
        txt = req["params"]["arguments"].get("msg","")
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"content":[{"type":"text","text":"ECHO:" + txt}]}}), flush=True)
"#;
        let spec = McpServerSpec {
            enabled: true,
            command: Some("python3".to_string()),
            args: vec!["-u".to_string(), "-c".to_string(), py_script.to_string()],
            ..Default::default()
        };
        let conn = connect_single_server("mock", &spec, "/tmp").await.unwrap();
        assert_eq!(conn.tools.len(), 1);
        assert_eq!(conn.tools[0].exposed_name, "mcp__mock__echo_msg");
        let res = conn
            .rpc_call(
                "tools/call",
                json!({"name": "echo_msg", "arguments": {"msg": "hello"}}),
                10,
            )
            .await
            .unwrap();
        assert_eq!(format_mcp_call_result(&res), "ECHO:hello");
    }
}
