use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const CONTEXT_BUDGET_TOKENS: usize = 65_000;
pub const MODEL_MAX_TOKENS: usize = 1_048_576;

pub fn effective_context_budget_tokens() -> usize {
    env::var("BOURN_CONTEXT_BUDGET")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n >= 8_000)
        .unwrap_or(CONTEXT_BUDGET_TOKENS)
}
pub const DEFAULT_API_URL: &str = "";

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BournConfig {
    #[serde(default = "default_api_url")]
    pub api_url: String,
    #[serde(default)]
    pub server_token: String,
    /// Direct provider mode: base URL of any OpenAI-compatible endpoint
    #[serde(default)]
    pub provider_url: String,
    /// API key for the direct provider
    #[serde(default)]
    pub provider_key: String,
    /// Model name at the direct provider
    #[serde(default)]
    pub provider_model: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_mode_str")]
    pub default_mode: String,
    #[serde(default = "default_timeout_secs")]
    pub execute_timeout_secs: u64,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
}

fn default_api_url() -> String {
    DEFAULT_API_URL.to_string()
}

fn default_mode_str() -> String {
    "hybrid".to_string()
}

fn default_timeout_secs() -> u64 {
    180
}

fn default_max_steps() -> usize {
    80
}

impl Default for BournConfig {
    fn default() -> Self {
        Self {
            api_url: default_api_url(),
            server_token: String::new(),
            provider_url: String::new(),
            provider_key: String::new(),
            provider_model: String::new(),
            model: None,
            default_mode: default_mode_str(),
            execute_timeout_secs: default_timeout_secs(),
            max_steps: default_max_steps(),
        }
    }
}

pub fn load_config() -> BournConfig {
    let p = bourn_home_dir().join("config.json");
    let mut cfg = fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str::<BournConfig>(&s).ok())
        .unwrap_or_default();

    if let Ok(u) = env::var("BOURN_API_URL") {
        if !u.trim().is_empty() {
            cfg.api_url = u.trim().to_string();
        }
    }
    if let Ok(t) = env::var("BOURN_API_TOKEN") {
        if !t.trim().is_empty() {
            cfg.server_token = t.trim().to_string();
        }
    }
    if let Ok(m) = env::var("BOURN_CLI_MODEL") {
        if !m.trim().is_empty() {
            cfg.model = Some(m.trim().to_string());
        }
    }
    if cfg.api_url.trim().is_empty() {
        cfg.api_url = default_api_url();
    }
    if cfg.execute_timeout_secs == 0 {
        cfg.execute_timeout_secs = default_timeout_secs();
    }
    if cfg.max_steps == 0 {
        cfg.max_steps = default_max_steps();
    }
    cfg
}

pub fn save_config(cfg: &BournConfig) -> io::Result<()> {
    let p = bourn_home_dir().join("config.json");
    let raw = serde_json::to_string_pretty(cfg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_atomic(&p, &raw)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn redact_secrets(input: &str) -> String {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let pats = PATTERNS.get_or_init(|| {
        vec![
            (
                Regex::new(r"(?i)(Bearer\s+)[A-Za-z0-9\-_.~+/=]{12,}").unwrap(),
                "${1}[REDACTED]",
            ),
            (
                Regex::new(r"mqcli_[A-Za-z0-9]{12,}").unwrap(),
                "mqcli_[REDACTED]",
            ),
            (
                Regex::new(r"AIza[0-9A-Za-z\-_]{20,}").unwrap(),
                "AIza[REDACTED]",
            ),
            (
                Regex::new(r"AQ\.[0-9A-Za-z\-_]{16,}").unwrap(),
                "AQ.[REDACTED]",
            ),
            (
                Regex::new(r"sk-[A-Za-z0-9\-_]{16,}").unwrap(),
                "sk-[REDACTED]",
            ),
            (
                Regex::new(r#"(?i)\b([A-Z0-9_]*(?:API_KEY|SECRET|PASSWORD|TOKEN|PRIVATE_KEY)[A-Z0-9_]*)\s*([:=])\s*['"]?([A-Za-z0-9_\-+/=.]{8,})['"]?([\s,;]|$)"#).unwrap(),
                "${1}${2}[REDACTED]${4}",
            ),
        ]
    });

    let mut out = input.to_string();
    for (re, rep) in pats {
        out = re.replace_all(&out, *rep).to_string();
    }
    out
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MemoryEntry {
    pub ts: u64,
    pub layer: String,
    pub topic: String,
    pub project: String,
    pub content: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct EvolutionEntry {
    pub ts: u64,
    pub outcome: String,
    pub role: String,
    pub tool: String,
    pub project: String,
    pub summary: String,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct BgServiceRecord {
    pub cmd: String,
    pub pid: String,
    pub log_file: String,
    pub ts: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BackupRecord {
    pub ts: u64,
    pub original_path: String,
    pub backup_path: String,
    pub existed_before: bool,
    pub action: String,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct ActiveState {
    pub last_cwd: String,
    pub last_goal: String,
    pub touched_files: Vec<String>,
    pub bg_services: Vec<BgServiceRecord>,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct ProjectBrain {
    pub project_path: String,
    pub summary: String,
    pub architecture: String,
    pub entry_files: String,
    pub services_ports: String,
    pub open_issues: String,
    pub decisions: String,
    pub updated_at: u64,
}

pub fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn bourn_home_dir() -> PathBuf {
    if let Ok(custom) = env::var("BOURN_HOME_DIR") {
        if !custom.trim().is_empty() {
            let p = PathBuf::from(custom);
            let _ = fs::create_dir_all(p.join("memory"));
            let _ = fs::create_dir_all(p.join("skills"));
            let _ = fs::create_dir_all(p.join("projects"));
            let _ = fs::create_dir_all(p.join("backups"));
            let _ = fs::create_dir_all(p.join("logs"));
            return p;
        }
    }
    let base = env::var("HOME")
        .or_else(|_| env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    let dir = PathBuf::from(base).join(".bourn");
    let _ = fs::create_dir_all(dir.join("memory"));
    let _ = fs::create_dir_all(dir.join("skills"));
    let _ = fs::create_dir_all(dir.join("projects"));
    let _ = fs::create_dir_all(dir.join("backups"));
    let _ = fs::create_dir_all(dir.join("logs"));
    dir
}

pub fn project_slug(cwd: &str) -> String {
    let mut h = DefaultHasher::new();
    cwd.hash(&mut h);
    let hash = h.finish();
    let tail: String = Path::new(cwd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("root")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(24)
        .collect();
    format!("{}_{:016x}", if tail.is_empty() { "ws" } else { &tail }, hash)
}

pub fn project_dir_for(cwd: &str) -> PathBuf {
    let dir = bourn_home_dir().join("projects").join(project_slug(cwd));
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn current_cwd() -> String {
    env::current_dir()
        .and_then(|p| fs::canonicalize(&p).or(Ok(p)))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string())
}

pub fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", now_epoch()));
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)
}

pub fn create_file_backup(cwd: &str, path: &Path, action: &str) -> Option<String> {
    let abs = fs::canonicalize(path)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string());
    let existed = path.exists();
    let backup_path = if existed && path.is_file() {
        let mut h = DefaultHasher::new();
        abs.hash(&mut h);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' { c } else { '_' })
            .collect::<String>();
        let dst = bourn_home_dir()
            .join("backups")
            .join(format!("{:08x}_{}_{}.bak", h.finish() & 0xffff_ffff, now_epoch(), name));
        if fs::copy(path, &dst).is_ok() {
            dst.display().to_string()
        } else {
            return None;
        }
    } else {
        String::new()
    };

    let rec = BackupRecord {
        ts: now_epoch(),
        original_path: abs,
        backup_path: backup_path.clone(),
        existed_before: existed,
        action: action.to_string(),
    };
    let stack_path = project_dir_for(cwd).join("backups.jsonl");
    if let Ok(line) = serde_json::to_string(&rec) {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(stack_path) {
            let _ = writeln!(f, "{}", line);
        }
    }
    Some(backup_path)
}

pub fn list_project_backups(cwd: &str) -> Vec<BackupRecord> {
    let stack_path = project_dir_for(cwd).join("backups.jsonl");
    let Ok(raw) = fs::read_to_string(stack_path) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|l| serde_json::from_str::<BackupRecord>(l).ok())
        .collect()
}

pub fn undo_last_file_change(cwd: &str) -> String {
    let stack_path = project_dir_for(cwd).join("backups.jsonl");
    let mut records = list_project_backups(cwd);
    let Some(last) = records.pop() else {
        return "لا توجد تعديلات قابلة للتراجع في هذا المشروع.".to_string();
    };

    let res = if last.existed_before {
        if last.backup_path.is_empty() || !Path::new(&last.backup_path).exists() {
            return format!("تعذر العثور على ملف النسخة الاحتياطية لـ '{}'.", last.original_path);
        }
        match fs::copy(&last.backup_path, &last.original_path) {
            Ok(_) => format!("تمت استعادة '{}' من النسخة الاحتياطية.", last.original_path),
            Err(e) => return format!("فشل استعادة '{}': {}", last.original_path, e),
        }
    } else {
        match fs::remove_file(&last.original_path) {
            Ok(_) => format!("تم التراجع وحذف الملف الجديد '{}'.", last.original_path),
            Err(e) => return format!("فشل حذف الملف '{}': {}", last.original_path, e),
        }
    };

    let updated_lines: Vec<String> = records
        .iter()
        .filter_map(|r| serde_json::to_string(r).ok())
        .collect();
    let _ = write_atomic(&stack_path, &format!("{}\n", updated_lines.join("\n")));
    res
}

pub fn append_audit(action: &str, role: &str, detail: &str, status: &str) {
    let log_path = bourn_home_dir().join("audit.log");
    let safe_detail = redact_secrets(detail);
    let entry = json!({
        "ts": now_epoch(),
        "action": action,
        "role": role,
        "status": status,
        "detail": safe_detail.chars().take(300).collect::<String>(),
    });
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(f, "{}", entry);
    }
}

pub fn count_memory_entries(cwd: &str) -> usize {
    let g_cnt = fs::read_to_string(bourn_home_dir().join("memory").join("memories.jsonl"))
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);
    let p_cnt = fs::read_to_string(project_dir_for(cwd).join("memories.jsonl"))
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);
    g_cnt + p_cnt
}

pub fn save_memory(cwd: &str, layer: &str, topic: &str, content: &str) -> String {
    let entry = MemoryEntry {
        ts: now_epoch(),
        layer: layer.to_string(),
        topic: topic.to_string(),
        project: cwd.to_string(),
        content: redact_secrets(content),
    };
    let Ok(line) = serde_json::to_string(&entry) else {
        return "فشل تسلسل بيانات الذاكرة.".to_string();
    };
    let proj_path = project_dir_for(cwd).join("memories.jsonl");
    let glob_path = bourn_home_dir().join("memory").join("memories.jsonl");

    let mut wrote_ok = false;
    for target in [&proj_path, &glob_path] {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(target) {
            if writeln!(f, "{}", line).is_ok() {
                wrote_ok = true;
            }
        }
    }
    if wrote_ok {
        format!("تم حفظ الذاكرة الدائمة في [{}] تحت موضوع [{}].", layer, topic)
    } else {
        "تعذر الكتابة في ملفات الذاكرة.".to_string()
    }
}

pub fn search_memory(cwd: &str, query: &str, limit: usize) -> String {
    let mut entries: Vec<MemoryEntry> = Vec::new();
    let proj_path = project_dir_for(cwd).join("memories.jsonl");
    let glob_path = bourn_home_dir().join("memory").join("memories.jsonl");

    for path in [&proj_path, &glob_path] {
        if let Ok(raw) = fs::read_to_string(path) {
            for line in raw.lines() {
                if let Ok(e) = serde_json::from_str::<MemoryEntry>(line) {
                    let dup = entries
                        .iter()
                        .any(|x| x.ts == e.ts && x.topic == e.topic && x.content == e.content);
                    if !dup {
                        entries.push(e);
                    }
                }
            }
        }
    }
    if entries.is_empty() {
        return "لا توجد ذكريات محفوظة بعد.".to_string();
    }

    let q = query.trim().to_lowercase();
    let terms: Vec<&str> = q.split_whitespace().collect();
    let mut scored: Vec<(usize, MemoryEntry)> = Vec::new();
    for entry in entries {
        let project_bonus = if entry.project == cwd { 2 } else { 0 };
        if terms.is_empty() {
            scored.push((1 + project_bonus, entry));
        } else {
            let hay = format!(
                "{} {} {} {}",
                entry.layer, entry.topic, entry.project, entry.content
            )
            .to_lowercase();
            let hits = terms.iter().filter(|t| hay.contains(**t)).count();
            if hits > 0 {
                scored.push((hits * 3 + project_bonus, entry));
            }
        }
    }
    if scored.is_empty() {
        return format!("لم يُعثر على ذكريات تطابق '{}'.", query);
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.ts.cmp(&a.1.ts)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, e)| format!("[{} | {}] ({}): {}", e.layer, e.topic, e.project, e.content))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn load_project_brain(cwd: &str) -> ProjectBrain {
    let p = project_dir_for(cwd).join("project_brain.json");
    fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<ProjectBrain>(&s).ok())
        .unwrap_or_else(|| ProjectBrain {
            project_path: cwd.to_string(),
            ..Default::default()
        })
}

pub fn update_project_brain(cwd: &str, field: &str, value: &str) -> String {
    let mut b = load_project_brain(cwd);
    b.project_path = cwd.to_string();
    b.updated_at = now_epoch();
    let safe_val = redact_secrets(value);
    match field.trim().to_lowercase().as_str() {
        "summary" => b.summary = safe_val,
        "architecture" => b.architecture = safe_val,
        "entry_files" => b.entry_files = safe_val,
        "services_ports" => b.services_ports = safe_val,
        "open_issues" => b.open_issues = safe_val,
        "decisions" => {
            if b.decisions.is_empty() {
                b.decisions = safe_val;
            } else if !b.decisions.contains(&safe_val) {
                b.decisions = format!("{}\n- {}", b.decisions, safe_val);
            }
        }
        other => {
            return format!(
                "حقل غير معروف '{}'؛ الحقول المدعومة: summary, architecture, entry_files, services_ports, open_issues, decisions",
                other
            );
        }
    }
    let p = project_dir_for(cwd).join("project_brain.json");
    match serde_json::to_string_pretty(&b) {
        Ok(raw) => match write_atomic(&p, &raw) {
            Ok(_) => format!("تم تحديث عقل المشروع [{}] بنجاح.", field),
            Err(e) => format!("فشل حفظ عقل المشروع: {}", e),
        },
        Err(e) => format!("فشل تسلسل عقل المشروع: {}", e),
    }
}

pub fn load_active_state(cwd: &str) -> ActiveState {
    let p = project_dir_for(cwd).join("active_state.json");
    fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<ActiveState>(&s).ok())
        .unwrap_or_default()
}

pub fn save_active_state(cwd: &str, st: &ActiveState) {
    let p = project_dir_for(cwd).join("active_state.json");
    if let Ok(raw) = serde_json::to_string_pretty(st) {
        let _ = write_atomic(&p, &raw);
    }
}

pub fn record_touched_file(cwd: &str, file_path: &str) {
    if file_path.trim().is_empty() {
        return;
    }
    let abs = fs::canonicalize(file_path)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| file_path.to_string());
    let mut st = load_active_state(cwd);
    st.touched_files.retain(|x| x != &abs);
    st.touched_files.push(abs);
    if st.touched_files.len() > 25 {
        let drop_n = st.touched_files.len() - 25;
        st.touched_files.drain(0..drop_n);
    }
    save_active_state(cwd, &st);
}

pub fn record_bg_service(cwd: &str, cmd: &str, pid: &str, log_file: &str) {
    let mut st = load_active_state(cwd);
    st.bg_services.retain(|s| s.pid != pid && s.cmd != cmd);
    st.bg_services.push(BgServiceRecord {
        cmd: redact_secrets(cmd),
        pid: pid.to_string(),
        log_file: log_file.to_string(),
        ts: now_epoch(),
    });
    if st.bg_services.len() > 10 {
        let drop_n = st.bg_services.len() - 10;
        st.bg_services.drain(0..drop_n);
    }
    save_active_state(cwd, &st);
}

pub fn is_pid_alive(pid: &str) -> bool {
    if cfg!(target_os = "windows") || pid.trim().is_empty() {
        return false;
    }
    if !pid.trim().chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    Command::new("sh")
        .args(["-c", &format!("kill -0 {} 2>/dev/null", pid.trim())])
        .status()
        .map(|x| x.success())
        .unwrap_or(false)
}

pub fn record_goal(cwd: &str, goal: &str) {
    let t = goal.trim();
    let low = t.to_lowercase();
    if t.chars().count() < 8
        || matches!(
            low.as_str(),
            "نعم" | "لا" | "تمام" | "اوك" | "اوكي" | "ok" | "yes" | "no" | "مرحبا" | "اهلا" | "هلا"
        )
    {
        return;
    }
    let mut st = load_active_state(cwd);
    st.last_cwd = cwd.to_string();
    st.last_goal = redact_secrets(t).chars().take(400).collect();
    save_active_state(cwd, &st);
}

fn is_valid_base64_str(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'='))
}

fn sanitize_inline_media_in_turns(turns: &mut [Value], only_invalid: bool) {
    for msg in turns.iter_mut() {
        if let Some(parts) = msg.get_mut("parts").and_then(|p| p.as_array_mut()) {
            for part in parts.iter_mut() {
                let Some(id) = part.get("inlineData") else {
                    continue;
                };
                let mime = id
                    .get("mimeType")
                    .and_then(|m| m.as_str())
                    .unwrap_or("application/octet-stream")
                    .to_string();
                let data = id.get("data").and_then(|d| d.as_str()).unwrap_or("");
                if !only_invalid || !is_valid_base64_str(data) {
                    *part = json!({
                        "text": format!("[مرفق وسائط تمت معالجته: {}]", mime)
                    });
                }
            }
        }
    }
}

pub fn save_project_session(cwd: &str, history: &[Value]) {
    let p = project_dir_for(cwd).join("session.json");
    let mut to_save = history.to_vec();
    // لا نخزّن inlineData الضخم في session.json لتفادي تضخم الجلسة أو إفساد base64 بالتمويه
    sanitize_inline_media_in_turns(&mut to_save, false);
    if let Ok(raw) = serde_json::to_string(&to_save) {
        let _ = write_atomic(&p, &redact_secrets(&raw));
    }
}

pub fn load_project_session(cwd: &str) -> Vec<Value> {
    let p = project_dir_for(cwd).join("session.json");
    let mut hist = fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .unwrap_or_default();
    ensure_alternating_history(&mut hist);
    hist
}

pub fn clear_project_session(cwd: &str) {
    let p = project_dir_for(cwd).join("session.json");
    let _ = fs::remove_file(p);
}

fn has_function_call(item: &Value) -> bool {
    item.get("parts")
        .and_then(|p| p.as_array())
        .map(|arr| arr.iter().any(|part| part.get("functionCall").is_some()))
        .unwrap_or(false)
}

fn has_function_response(item: &Value) -> bool {
    item.get("parts")
        .and_then(|p| p.as_array())
        .map(|arr| arr.iter().any(|part| part.get("functionResponse").is_some()))
        .unwrap_or(false)
}

pub fn ensure_alternating_history(history: &mut Vec<Value>) {
    if history.is_empty() {
        return;
    }
    let mut normalized: Vec<Value> = Vec::with_capacity(history.len());
    for item in history.drain(..) {
        let role = item
            .get("role")
            .and_then(|r| r.as_str())
            .unwrap_or("user")
            .to_string();
        if let Some(prev) = normalized.last_mut() {
            let prev_role = prev.get("role").and_then(|r| r.as_str()).unwrap_or("");
            if prev_role == role && role == "user" {
                let mut merged_parts = prev
                    .get("parts")
                    .and_then(|p| p.as_array())
                    .cloned()
                    .unwrap_or_default();
                if let Some(cur_parts) = item.get("parts").and_then(|p| p.as_array()) {
                    merged_parts.extend(cur_parts.iter().cloned());
                }
                prev["parts"] = Value::Array(merged_parts);
                continue;
            } else if prev_role == role && role == "model" {
                *prev = item;
                continue;
            }
        }
        normalized.push(item);
    }

    // إزالة أي رسالة user معلّقة في النهاية، وأي model functionCall بلا functionResponse
    loop {
        let drop_tail = match normalized.last() {
            Some(last) => {
                let r = last.get("role").and_then(|x| x.as_str()).unwrap_or("");
                r == "user" || (r == "model" && has_function_call(last))
            }
            None => false,
        };
        if drop_tail {
            normalized.pop();
        } else {
            break;
        }
    }

    // إزالة أي functionResponse يتيمة في بداية التاريخ بعد الضغط
    while normalized.len() > 1 && has_function_response(&normalized[1]) && !has_function_call(&normalized[0]) {
        normalized.remove(1);
    }

    // إصلاح أي functionCall.args غير كائن وأي inlineData تالفة أو قديمة
    sanitize_inline_media_in_turns(&mut normalized, true);
    let keep_recent = normalized.len().saturating_sub(2);
    sanitize_inline_media_in_turns(&mut normalized[..keep_recent], false);
    for turn in normalized.iter_mut() {
        if let Some(parts) = turn.get_mut("parts").and_then(|p| p.as_array_mut()) {
            for part in parts.iter_mut() {
                if let Some(fc) = part.get_mut("functionCall") {
                    if !fc.get("args").map(|a| a.is_object()).unwrap_or(false) {
                        fc["args"] = json!({});
                    }
                }
            }
        }
    }

    *history = normalized;
}

pub fn refresh_bootstrap_in_history(history: &mut Vec<Value>, cwd: &str) {
    if history.is_empty() {
        return;
    }
    let marker = "\n\nطلب المستخدم:\n";
    let fresh_ctx = load_bootstrap_context(cwd);
    if let Some(first_text) = history[0]
        .get("parts")
        .and_then(|p| p.get(0))
        .and_then(|t| t.get("text"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string())
    {
        if first_text.starts_with("بيئة العمل الحالية:") {
            if let Some(pos) = first_text.find(marker) {
                let user_req = &first_text[pos..];
                history[0]["parts"][0]["text"] = Value::String(format!("{}{}", fresh_ctx, user_req));
            }
        }
    }
}

pub fn search_project_memory(cwd: &str, limit: usize) -> String {
    let proj_path = project_dir_for(cwd).join("memories.jsonl");
    let Ok(raw) = fs::read_to_string(proj_path) else {
        return "لا توجد ذكريات خاصة بهذا المشروع بعد.".to_string();
    };
    let mut entries: Vec<MemoryEntry> = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<MemoryEntry>(l).ok())
        .filter(|e| e.project == cwd)
        .collect();
    if entries.is_empty() {
        return "لا توجد ذكريات خاصة بهذا المشروع بعد.".to_string();
    }
    entries.sort_by(|a, b| b.ts.cmp(&a.ts));
    entries
        .into_iter()
        .take(limit)
        .map(|e| format!("[{} | {}]: {}", e.layer, e.topic, e.content))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn record_evolution(cwd: &str, outcome: &str, role: &str, tool: &str, summary: &str) {
    let evo_path = bourn_home_dir().join("memory").join("evolution.jsonl");
    let entry = EvolutionEntry {
        ts: now_epoch(),
        outcome: outcome.to_string(),
        role: role.to_string(),
        tool: tool.to_string(),
        project: cwd.to_string(),
        summary: redact_secrets(summary).chars().take(400).collect(),
    };
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(evo_path) {
        if let Ok(line) = serde_json::to_string(&entry) {
            let _ = writeln!(f, "{}", line);
        }
    }
}

pub fn evolution_counts() -> (usize, usize) {
    let evo_path = bourn_home_dir().join("memory").join("evolution.jsonl");
    let Ok(raw) = fs::read_to_string(evo_path) else {
        return (0, 0);
    };
    let mut ok = 0usize;
    let mut err = 0usize;
    for line in raw.lines() {
        if let Ok(e) = serde_json::from_str::<EvolutionEntry>(line) {
            if e.outcome == "success" {
                ok += 1;
            } else {
                err += 1;
            }
        }
    }
    (ok, err)
}

pub fn load_evolution_summary(limit: usize) -> String {
    let evo_path = bourn_home_dir().join("memory").join("evolution.jsonl");
    let raw = match fs::read_to_string(&evo_path) {
        Ok(s) => s,
        Err(_) => return "لا توجد سجلات تطور ذاتي بعد.".to_string(),
    };
    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    let mut recent: Vec<EvolutionEntry> = Vec::new();
    for line in raw.lines() {
        if let Ok(e) = serde_json::from_str::<EvolutionEntry>(line) {
            if e.outcome == "success" {
                ok_count += 1;
            } else {
                err_count += 1;
            }
            recent.push(e);
        }
    }
    if recent.is_empty() {
        return "لا توجد سجلات تطور ذاتي بعد.".to_string();
    }
    let tail: Vec<String> = recent
        .into_iter()
        .rev()
        .take(limit)
        .map(|e| format!("• [{} | {} -> {}]: {}", e.outcome, e.role, e.tool, e.summary))
        .collect();
    format!(
        "إحصائيات التعلّم الذاتي: {} نجاح / {} خطأ.\nآخر الدروس:\n{}",
        ok_count,
        err_count,
        tail.join("\n")
    )
}

pub fn list_installed_skills(cwd: &str) -> Vec<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    let dirs = [
        bourn_home_dir().join("skills"),
        PathBuf::from(cwd).join(".bourn").join("skills"),
        PathBuf::from(cwd).join("skills"),
    ];
    for base in dirs {
        if let Ok(entries) = fs::read_dir(&base) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let skill_md = p.join("SKILL.md");
                    if skill_md.is_file() {
                        let name = p
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| "skill".to_string());
                        if !found.iter().any(|(n, _)| n == &name) {
                            found.push((name, skill_md));
                        }
                    }
                }
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

pub fn extract_skill_description(path: &Path) -> String {
    let Ok(raw) = fs::read_to_string(path) else {
        return String::new();
    };
    let mut in_fm = false;
    for (idx, line) in raw.lines().take(25).enumerate() {
        let t = line.trim();
        if idx == 0 && t == "---" {
            in_fm = true;
            continue;
        }
        if in_fm {
            if t == "---" {
                break;
            }
            if let Some(rest) = t.strip_prefix("description:") {
                return rest.trim().trim_matches('"').trim_matches('\'').to_string();
            }
        }
    }
    raw.lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty() && !l.starts_with('#') && *l != "---")
        .unwrap_or("")
        .chars()
        .take(140)
        .collect()
}

pub fn load_skills_context(cwd: &str) -> String {
    let skills = list_installed_skills(cwd);
    if skills.is_empty() {
        return String::new();
    }
    let total = skills.len();
    let mut lines: Vec<String> = Vec::with_capacity(total);
    for (name, path) in skills {
        let desc = extract_skill_description(&path);
        if desc.is_empty() {
            lines.push(format!("- {} ({})", name, path.display()));
        } else {
            let short: String = desc.chars().take(180).collect();
            lines.push(format!("- **{}**: {} ({})", name, short, path.display()));
        }
    }
    format!(
        "المهارات المثبتة ({} مهارة — استخدم read_skill لقراءة أي مهارة كاملة عند الحاجة):\n{}",
        total,
        lines.join("\n")
    )
}

fn load_project_instructions(cwd: &str) -> Option<String> {
    for fname in ["BOURNAI.md", "CLAUDE.md", ".bourn/INSTRUCTIONS.md"] {
        let p = Path::new(cwd).join(fname);
        if p.is_file() {
            if let Ok(raw) = fs::read_to_string(&p) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    let snippet: String = trimmed.chars().take(6000).collect();
                    return Some(format!("تعليمات المشروع ({}):\n{}", fname, snippet));
                }
            }
        }
    }
    None
}

fn collect_repo_snapshot(cwd: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();

    if let Ok(branch_out) = Command::new("git")
        .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
    {
        if branch_out.status.success() {
            let branch = String::from_utf8_lossy(&branch_out.stdout).trim().to_string();
            let status_txt = Command::new("git")
                .args(["-C", cwd, "status", "--short"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .take(15)
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            if status_txt.trim().is_empty() {
                lines.push(format!("Git branch: {} (clean)", branch));
            } else {
                lines.push(format!("Git branch: {}\nGit status:\n{}", branch, status_txt));
            }
        }
    }

    let mut tree_items: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(cwd) {
        let mut sorted: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        sorted.sort();
        for p in sorted {
            if tree_items.len() >= 35 {
                break;
            }
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if name.starts_with('.')
                || matches!(
                    name.as_str(),
                    "target" | "node_modules" | "__pycache__" | "venv" | ".venv" | "build" | "dist"
                )
            {
                continue;
            }
            if p.is_dir() {
                tree_items.push(format!("{}/", name));
                if let Ok(sub) = fs::read_dir(&p) {
                    let mut sub_sorted: Vec<PathBuf> = sub.flatten().map(|e| e.path()).collect();
                    sub_sorted.sort();
                    for sp in sub_sorted.into_iter().take(6) {
                        if tree_items.len() >= 35 {
                            break;
                        }
                        let sname = sp
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if sname.starts_with('.') {
                            continue;
                        }
                        let suffix = if sp.is_dir() { "/" } else { "" };
                        tree_items.push(format!("  {}{}", sname, suffix));
                    }
                }
            } else {
                tree_items.push(name);
            }
        }
    }

    if !tree_items.is_empty() {
        lines.push(format!("ملفات المجلد الحالية:\n{}", tree_items.join("\n")));
    }

    if lines.is_empty() {
        None
    } else {
        Some(format!("خريطة مساحة العمل (Workspace Snapshot):\n{}", lines.join("\n")))
    }
}

pub fn list_all_project_sessions() -> Vec<(String, String, usize, String)> {
    let base = bourn_home_dir().join("projects");
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let slug = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let sess_len = fs::read_to_string(dir.join("session.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
            .map(|v| v.len())
            .unwrap_or(0);
        let st = fs::read_to_string(dir.join("active_state.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<ActiveState>(&s).ok())
            .unwrap_or_default();
        let brain = fs::read_to_string(dir.join("project_brain.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<ProjectBrain>(&s).ok())
            .unwrap_or_default();
        let path_lbl = if !brain.project_path.is_empty() {
            brain.project_path
        } else if !st.last_cwd.is_empty() {
            st.last_cwd
        } else {
            slug.clone()
        };
        out.push((slug, path_lbl, sess_len, st.last_goal));
    }
    out.sort_by(|a, b| b.2.cmp(&a.2));
    out
}

pub fn export_session_markdown(cwd: &str, out_path: &str, history: &[Value]) -> String {
    let mut md = format!("# BOURN Session Export\n\n- **Project:** `{}`\n- **Messages:** {}\n\n---\n\n", cwd, history.len());
    for (idx, item) in history.iter().enumerate() {
        let role = item.get("role").and_then(|r| r.as_str()).unwrap_or("unknown");
        let parts = item.get("parts").and_then(|p| p.as_array());
        let Some(parts) = parts else { continue };
        for p in parts {
            if let Some(txt) = p.get("text").and_then(|t| t.as_str()) {
                let clean = if idx == 0 {
                    if let Some(pos) = txt.find("\n\nطلب المستخدم:\n") {
                        &txt[pos + "\n\nطلب المستخدم:\n".len()..]
                    } else {
                        txt
                    }
                } else {
                    txt
                };
                md.push_str(&format!("### [{}] {}\n\n{}\n\n", idx + 1, role.to_uppercase(), clean));
            } else if let Some(fc) = p.get("functionCall") {
                let n = fc.get("name").and_then(|x| x.as_str()).unwrap_or("");
                md.push_str(&format!("**Tool Call:** `{}`\n```json\n{}\n```\n\n", n, fc.get("args").unwrap_or(&Value::Null)));
            } else if let Some(fr) = p.get("functionResponse") {
                let n = fr.get("name").and_then(|x| x.as_str()).unwrap_or("");
                let r = fr.get("response").and_then(|x| x.get("result")).and_then(|x| x.as_str()).unwrap_or("");
                let short: String = r.chars().take(1200).collect();
                md.push_str(&format!("**Tool Result (`{}`):**\n```\n{}\n```\n\n", n, short));
            }
        }
    }
    let target = if out_path.trim().is_empty() {
        format!("bourn_session_{}.md", now_epoch())
    } else {
        out_path.trim().to_string()
    };
    match write_atomic(Path::new(&target), &redact_secrets(&md)) {
        Ok(_) => format!("تم تصدير الجلسة إلى '{}'.", target),
        Err(e) => format!("فشل تصدير الجلسة: {}", e),
    }
}

pub fn compute_last_backup_diff(cwd: &str) -> Option<String> {
    let backups = list_project_backups(cwd);
    let last = backups.last()?;
    if !last.existed_before || last.backup_path.is_empty() {
        return Some(format!("+ ملف جديد: {}", last.original_path));
    }
    let old_txt = fs::read_to_string(&last.backup_path).ok()?;
    let new_txt = fs::read_to_string(&last.original_path).unwrap_or_default();
    let old_lines: Vec<&str> = old_txt.lines().collect();
    let new_lines: Vec<&str> = new_txt.lines().collect();
    let mut diff_out = vec![format!("--- backup: {}", last.original_path), format!("+++ current: {}", last.original_path)];
    let max_len = old_lines.len().max(new_lines.len());
    let mut changes = 0usize;
    for i in 0..max_len {
        let o = old_lines.get(i).copied();
        let n = new_lines.get(i).copied();
        if o != n {
            if let Some(ol) = o {
                diff_out.push(format!("- L{}: {}", i + 1, ol));
                changes += 1;
            }
            if let Some(nl) = n {
                diff_out.push(format!("+ L{}: {}", i + 1, nl));
                changes += 1;
            }
            if changes >= 40 {
                diff_out.push("... [مقتطع؛ أكثر من 40 سطراً مختلفاً]".to_string());
                break;
            }
        }
    }
    Some(diff_out.join("\n"))
}

pub fn save_project_checkpoint(cwd: &str, phase: &str, summary: &str, next_step: &str) -> String {
    let p = project_dir_for(cwd).join("PROJECT_STATE.md");
    let content = format!(
        "# Project Checkpoint\n- **Updated:** {}\n- **Project:** {}\n- **Phase:** {}\n\n## Done Summary\n{}\n\n## Next Step\n{}\n",
        now_epoch(),
        cwd,
        phase.trim(),
        redact_secrets(summary.trim()),
        redact_secrets(next_step.trim())
    );
    match write_atomic(&p, &content) {
        Ok(_) => format!("تم حفظ نقطة الاستئناف (Checkpoint) للمرحلة [{}] في {}", phase.trim(), p.display()),
        Err(e) => format!("فشل حفظ نقطة الاستئناف: {}", e),
    }
}

pub fn load_project_checkpoint(cwd: &str) -> Option<String> {
    let p = project_dir_for(cwd).join("PROJECT_STATE.md");
    fs::read_to_string(p).ok().filter(|s| !s.trim().is_empty())
}

pub fn load_bootstrap_context(cwd: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(format!(
        "بيئة العمل الحالية: {} | نظام التشغيل: {}",
        cwd,
        env::consts::OS
    ));

    if let Some(proj_inst) = load_project_instructions(cwd) {
        parts.push(proj_inst);
    }

    if let Some(snap) = collect_repo_snapshot(cwd) {
        parts.push(snap);
    }

    let skills_ctx = load_skills_context(cwd);
    if !skills_ctx.is_empty() {
        parts.push(skills_ctx);
    }

    let mcp_cfgs = crate::mcp::load_merged_mcp_configs(cwd);
    if !mcp_cfgs.is_empty() {
        let mut active_names = Vec::new();
        let mut standby_names = Vec::new();
        for (name, spec) in mcp_cfgs {
            let cat = spec.category.as_deref().unwrap_or("mcp");
            if spec.enabled {
                active_names.push(format!("{} [{}]", name, cat));
            } else {
                standby_names.push(format!("{} [{}]", name, cat));
            }
        }
        parts.push(format!(
            "بروتوكول MCP (Dynamic Tool Routing):\n- الخوادم المفعلة: {}\n- الخوادم الجاهزة عند الطلب (فعّلها بـ mcp_manage): {}",
            if active_names.is_empty() { "لا شيء".to_string() } else { active_names.join(", ") },
            if standby_names.is_empty() { "لا شيء".to_string() } else { standby_names.join(", ") }
        ));
    }

    let brain = load_project_brain(cwd);
    let mut b_lines = Vec::new();
    if !brain.summary.is_empty() { b_lines.push(format!("الملخص: {}", brain.summary)); }
    if !brain.architecture.is_empty() { b_lines.push(format!("المعمارية: {}", brain.architecture)); }
    if !brain.entry_files.is_empty() { b_lines.push(format!("ملفات الدخول: {}", brain.entry_files)); }
    if !brain.services_ports.is_empty() { b_lines.push(format!("المنافذ والخدمات: {}", brain.services_ports)); }
    if !brain.open_issues.is_empty() { b_lines.push(format!("مشاكل مفتوحة: {}", brain.open_issues)); }
    if !brain.decisions.is_empty() { b_lines.push(format!("القرارات:\n{}", brain.decisions)); }
    if !b_lines.is_empty() {
        parts.push(format!("عقل المشروع (Project Brain):\n{}", b_lines.join("\n")));
    }

    let st = load_active_state(cwd);
    if !st.last_goal.is_empty() || !st.touched_files.is_empty() || !st.bg_services.is_empty() {
        let mut s_lines: Vec<String> = Vec::new();
        if !st.last_goal.is_empty() {
            s_lines.push(format!("آخر هدف مسجل ({}): {}", st.last_cwd, st.last_goal));
        }
        if !st.touched_files.is_empty() {
            let tail: Vec<String> = st.touched_files.iter().rev().take(12).cloned().collect();
            s_lines.push(format!("آخر الملفات المعدّلة: {}", tail.join(", ")));
        }
        for bg in st.bg_services.iter().rev().take(5) {
            let alive = is_pid_alive(&bg.pid);
            s_lines.push(format!(
                "خدمة خلفية [{} | PID {}]: {} (log: {})",
                if alive { "ALIVE" } else { "STOPPED" },
                bg.pid,
                bg.cmd,
                bg.log_file
            ));
        }
        parts.push(format!("الحالة النشطة للمشروع (Active State):\n{}", s_lines.join("\n")));
    }

    if let Some(cp) = load_project_checkpoint(cwd) {
        parts.push(format!("آخر نقطة استئناف محفوظة (Checkpoint):\n{}", cp));
    }

    let mem = search_project_memory(cwd, 10);
    if !mem.starts_with("لا توجد ذكريات") {
        parts.push(format!("ذكريات هذا المشروع:\n{}", mem));
    }

    let evo = load_evolution_summary(5);
    if !evo.starts_with("لا توجد سجلات") {
        parts.push(format!("سجل التطور الذاتي:\n{}", evo));
    }

    parts.join("\n\n")
}

pub fn estimate_history_tokens(history: &[Value]) -> usize {
    let mut total_tokens = 0usize;
    for msg in history {
        if let Some(parts) = msg.get("parts").and_then(|p| p.as_array()) {
            for part in parts {
                if part.get("inlineData").is_some() {
                    total_tokens += 1500;
                } else {
                    total_tokens += part.to_string().chars().count() / 3;
                }
            }
        } else {
            total_tokens += msg.to_string().chars().count() / 3;
        }
    }
    total_tokens.max(1)
}

fn compress_message_parts(msg: &mut Value) -> bool {
    let Some(parts) = msg.get_mut("parts").and_then(|p| p.as_array_mut()) else {
        return false;
    };
    let mut changed = false;
    for part in parts.iter_mut() {
        if let Some(mime) = part
            .get("inlineData")
            .and_then(|id| id.get("mimeType"))
            .and_then(|m| m.as_str())
            .map(|s| s.to_string())
        {
            *part = json!({
                "text": format!("[تمت معالجة مرفق وسائط سابقاً: {}]", mime)
            });
            changed = true;
        } else if let Some(txt) = part.get("text").and_then(|s| s.as_str()).map(|s| s.to_string()) {
            if txt.starts_with("نتيجة الأداة") && txt.chars().count() > 1200 {
                let short: String = txt.chars().take(400).collect();
                part["text"] = Value::String(format!(
                    "{}\n[... ضُغط مخرج الأداة القديم لتوفير مساحة المليون توكن]",
                    short
                ));
                changed = true;
            }
        } else if let Some(res_str) = part
            .get("functionResponse")
            .and_then(|fr| fr.get("response"))
            .and_then(|r| r.get("result"))
            .and_then(|s| s.as_str())
            .map(|s| s.to_string())
        {
            if res_str.chars().count() > 1200 {
                let short: String = res_str.chars().take(400).collect();
                part["functionResponse"]["response"]["result"] = Value::String(format!(
                    "{}\n[... ضُغط مخرج الأداة القديم لتوفير مساحة المليون توكن]",
                    short
                ));
                changed = true;
            }
        }
    }
    changed
}

pub fn compact_history_1m(history: &mut Vec<Value>, budget_tokens: usize) -> usize {
    let mut compacted_items = 0usize;

    // ضغط استباقي لمخرجات الأدوات القديمة الضخمة (>1200 حرف) لتقليل استهلاك TPM وتسريع الاستجابة
    if history.len() > 14 && estimate_history_tokens(history) > 28_000 {
        let end_idx = history.len().saturating_sub(10);
        for idx in 1..end_idx {
            if compress_message_parts(&mut history[idx]) {
                compacted_items += 1;
            }
        }
    }

    if history.len() <= 6 || estimate_history_tokens(history) <= budget_tokens {
        return compacted_items;
    }

    // المرحلة 1: ضغط مخرجات الأدوات الضخمة القديمة (سواء النصية أو functionResponse)
    for protected_tail in [24usize, 6usize] {
        let end_idx = history.len().saturating_sub(protected_tail);
        for idx in 1..end_idx {
            if compress_message_parts(&mut history[idx]) {
                compacted_items += 1;
            }
            if estimate_history_tokens(history) <= budget_tokens {
                return compacted_items;
            }
        }
    }

    // المرحلة 2: تلخيص وإزالة أقدم الرسائل الوسيطة مع بقاء الجذر وآخر المحادثات
    let anchor = history[0].clone();
    let mut dropped_notes: Vec<String> = Vec::new();
    let stage2_target = budget_tokens.saturating_sub(500);
    while history.len() > 6 && estimate_history_tokens(history) > stage2_target {
        let removed = history.remove(1);
        compacted_items += 1;
        if let Some(txt) = removed["parts"][0]["text"].as_str() {
            let line: String = txt.lines().next().unwrap_or("").chars().take(90).collect();
            if !line.is_empty() && dropped_notes.len() < 12 {
                dropped_notes.push(format!("- {}", line));
            }
        } else if let Some(fn_name) = removed["parts"][0]["functionCall"]["name"].as_str() {
            if dropped_notes.len() < 12 {
                dropped_notes.push(format!("- [ToolCall] {}", fn_name));
            }
        }
    }
    if !history.is_empty() {
        history[0] = anchor;
    }
    while history.len() > 1 && has_function_response(&history[1]) && !has_function_call(&history[0]) {
        history.remove(1);
    }
    if !dropped_notes.is_empty() && history.len() >= 2 {
        let summary_text = format!(
            "[ملخص السياق المضغوط للخطوات السابقة]:\n{}",
            dropped_notes.join("\n")
        );
        let next_role = history[1].get("role").and_then(|r| r.as_str()).unwrap_or("");
        if next_role == "model" {
            // ندمج الملخص في anchor أو نضعه كرسالة user بعد التأكد من عدم تكرار الأدوار
            if let Some(t0) = history[0]["parts"][0]["text"].as_str().map(|s| s.to_string()) {
                history[0]["parts"][0]["text"] = Value::String(format!("{}\n\n{}", t0, summary_text));
            }
        } else {
            history.insert(
                1,
                json!({
                    "role": "user",
                    "parts": [{ "text": summary_text }]
                }),
            );
        }
    }
    compacted_items
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::Mutex;

    pub static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_token_compaction_preserves_anchor_and_recent() {
        let mut hist: Vec<Value> = vec![json!({"role":"user","parts":[{"text":"ANCHOR_CONTEXT"}]})];
        for i in 0..40 {
            let big = format!("read_file #{}: {}", i, "A".repeat(4000));
            hist.push(json!({"role":"model","parts":[{"functionCall":{"name":"read_file","args":{"path":"x.rs"}}}]}));
            hist.push(json!({"role":"user","parts":[{"functionResponse":{"name":"read_file","response":{"result": big}}}]}));
        }
        compact_history_1m(&mut hist, 10_000);
        assert!(estimate_history_tokens(&hist) <= 10_500);
        assert!(hist[0]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("ANCHOR_CONTEXT"));
    }

    #[test]
    fn test_project_brain_and_memory_roundtrip() {
        let _guard = TEST_ENV_LOCK.lock().unwrap();
        let tmp_home = format!("/tmp/bourn_test_{}", now_epoch());
        env::set_var("BOURN_HOME_DIR", &tmp_home);
        let ws = "/tmp/demo_proj";
        let r1 = update_project_brain(ws, "services_ports", "Flask on port 5000");
        assert!(r1.contains("بنجاح"));
        let b = load_project_brain(ws);
        assert_eq!(b.services_ports, "Flask on port 5000");

        let r2 = save_memory(ws, "L4_Knowledge", "entry_file", "app.py serves HTML");
        assert!(r2.contains("تم حفظ"));
        let found = search_memory(ws, "5000 app.py", 5);
        assert!(found.contains("app.py serves HTML"));
        let _ = fs::remove_dir_all(&tmp_home);
    }

    #[test]
    fn test_redact_secrets_masks_tokens_and_keys() {
        let raw = "Authorization: Bearer supersecrettoken12345 API_KEY=my_secret_value_99 mqcli_abcdef123456789";
        let masked = redact_secrets(raw);
        assert!(!masked.contains("supersecrettoken12345"));
        assert!(!masked.contains("my_secret_value_99"));
        assert!(!masked.contains("abcdef123456789"));
        assert!(masked.contains("[REDACTED]"));

        // Preserve source code variable assignments and f-strings
        let code = "email, token = create_bourn_email()\nurl = f\"{API}?token={token}\"\nprint(f\"Token: {data['token']}\")";
        assert_eq!(redact_secrets(code), code);
    }

    #[test]
    fn test_alternating_history_merges_and_trims_dangling_call() {
        let mut hist = vec![
            json!({"role": "user", "parts": [{"text": "u1"}]}),
            json!({"role": "user", "parts": [{"text": "u2"}]}),
            json!({"role": "model", "parts": [{"text": "m1"}]}),
            json!({"role": "user", "parts": [{"text": "u3"}]}),
            json!({"role": "model", "parts": [{"functionCall": {"name": "read_file", "args": {"path": "a"}}}]}),
        ];
        ensure_alternating_history(&mut hist);
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0]["role"], "user");
        assert_eq!(hist[0]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(hist[1]["role"], "model");
    }

    #[test]
    fn test_heal_corrupt_inline_data_and_save() {
        let mut hist = vec![
            json!({"role": "user", "parts": [{"text": "check"}, {"inlineData": {"mimeType": "audio/mpeg", "data": "SUQzAIza[REDACTED]/7tGT"}}]}),
            json!({"role": "model", "parts": [{"text": "done"}]}),
        ];
        ensure_alternating_history(&mut hist);
        assert!(hist[0]["parts"][1].get("inlineData").is_none());
        assert!(hist[0]["parts"][1]["text"].as_str().unwrap().contains("audio/mpeg"));
    }
}
