use crate::mcp::{global_mcp, is_readonly_mcp_tool, McpServerSpec};
use crate::memory::{
    append_audit, create_file_backup, is_pid_alive, list_installed_skills, load_active_state,
    bourn_home_dir, now_epoch, record_bg_service, record_touched_file, redact_secrets, save_memory,
    save_project_checkpoint, search_memory, update_project_brain, write_atomic,
};
use crate::ui::{print_steps_checklist, print_tool_card, AMBER, CYAN, DIM, GREEN, RED, RST, WHITE};
use calamine::{open_workbook_auto, Reader};
use lopdf::Document as PdfDocument;
use regex::{Regex, RegexBuilder};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use sysinfo::{Disks, System};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::time::{timeout, Duration};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AutonomyMode {
    Supervised,
    Hybrid,
    Autonomous,
    Root,
}

impl AutonomyMode {
    pub fn label(&self) -> &'static str {
        match self {
            AutonomyMode::Supervised => "Supervised",
            AutonomyMode::Root => "ROOT",
            AutonomyMode::Hybrid => "Hybrid",
            AutonomyMode::Autonomous => "Autonomous",
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StepItem {
    pub title: String,
    pub status: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ToolCall {
    pub name: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct EditPatch {
    pub old_text: String,
    pub new_text: String,
}

pub fn is_read_only_tool_call(cwd: &str, call: &ToolCall) -> bool {
    if crate::tools_ext::handles(&call.name) {
        return crate::tools_ext::is_read_only(&call.name);
    }
    if call.name == "insta_manage" {
        let action = call.args.get("action").and_then(|a| a.as_str()).unwrap_or("");
        return crate::insta::is_read_only(action);
    }
    match call.name.as_str() {
        "list_dir"
        | "search_files"
        | "http_check"
        | "browser_open"
        | "web_search"
        | "memory_search"
        | "system_info"
        | "read_skill" => true,
        "read_file" | "read_media" | "read_document" => {
            let p = arg_str(&call.args, "path");
            !is_sensitive_or_outside_workspace(cwd, p, false)
        }
        "git_ops" => {
            let act = arg_str(&call.args, "action").to_ascii_lowercase();
            matches!(act.as_str(), "status" | "diff" | "log" | "branch" | "branches" | "show" | "")
        }
        "sqlite_query" => {
            let act = arg_str(&call.args, "action").to_ascii_lowercase();
            let sql = arg_str(&call.args, "sql").trim().to_ascii_uppercase();
            act == "tables" || act == "schema" || sql.starts_with("SELECT") || sql.starts_with("PRAGMA") || sql.starts_with("WITH")
        }
        n if n.starts_with("mcp__") => is_readonly_mcp_tool(n),
        _ => false,
    }
}

pub const MAX_INLINE_MEDIA_BYTES: u64 = 15 * 1024 * 1024;

pub fn encode_base64(input: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TBL[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TBL[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn detect_media_mime(path: &str) -> Option<&'static str> {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "heic" => Some("image/heic"),
        "heif" => Some("image/heif"),
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "ogg" | "oga" | "opus" => Some("audio/ogg"),
        "m4a" => Some("audio/mp4"),
        "aac" => Some("audio/aac"),
        "flac" => Some("audio/flac"),
        "amr" => Some("audio/amr"),
        "mp4" | "m4v" => Some("video/mp4"),
        "mov" => Some("video/quicktime"),
        "avi" => Some("video/x-msvideo"),
        "mkv" => Some("video/x-matroska"),
        "webm" => Some("video/webm"),
        "mpeg" | "mpg" => Some("video/mpeg"),
        "pdf" => Some("application/pdf"),
        _ => None,
    }
}

pub fn build_media_inline_part(path: &str) -> Result<(&'static str, Value, u64), String> {
    let meta = fs::metadata(path).map_err(|e| format!("تعذر الوصول للملف '{}': {}", path, e))?;
    if !meta.is_file() {
        return Err(format!("المسار '{}' ليس ملفاً.", path));
    }
    let size = meta.len();
    if size == 0 {
        return Err(format!("الملف '{}' فارغ (0 بايت).", path));
    }
    if size > MAX_INLINE_MEDIA_BYTES {
        return Err(format!(
            "حجم الملف '{}' ({:.2} MB) يتجاوز حد المعاينة المباشرة (15 MB)؛ استخدم execute مع أدوات مثل ffprobe/ffmpeg/python لفحصه.",
            path,
            size as f64 / (1024.0 * 1024.0)
        ));
    }
    let mime = detect_media_mime(path).ok_or_else(|| {
        format!(
            "صيغة الملف '{}' غير مدعومة كوسائط مباشرة (المدعوم: صور/صوت وموسيقى/فيديو/PDF).",
            path
        )
    })?;
    let bytes = fs::read(path).map_err(|e| format!("تعذر قراءة الملف '{}': {}", path, e))?;
    let b64 = encode_base64(&bytes);
    let part = serde_json::json!({
        "inlineData": {
            "mimeType": mime,
            "data": b64
        }
    });
    Ok((mime, part, size))
}

pub fn is_dangerous_command(cmd: &str) -> bool {
    let normalized = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let low = normalized.to_lowercase();

    static PATS: OnceLock<Vec<Regex>> = OnceLock::new();
    let regexes = PATS.get_or_init(|| {
        [
            r"\brm\s+([^|;&]*\s)?-[a-z]*[rf][a-z]*\b",
            r"\brm\s+.*--recursive",
            r"\bmkfs(\.[a-z0-9]+)?\b",
            r"\bdd\s+if=",
            r":\(\)\s*\{\s*:\|\s*:&\s*\}\s*;?\s*:",
            r"\b(shutdown|reboot|poweroff|halt)\b",
            r"\b(drop\s+(database|table|schema)|truncate\s+table)\b",
            r"\bchmod\s+(-[a-z]*r[a-z]*\s+)?777\s+/",
            r"\bchown\s+-[a-z]*r",
            r">\s*/dev/(sd|nvme|vd|hd)",
            r"\b(curl|wget)\b[^|]*\|\s*(sh|bash|zsh|python|python3)\b",
            r"\bgit\s+reset\s+--hard\b",
            r"\bgit\s+push\b.*(--force|-f\b)",
            r"\b(kill\s+-9|pkill|killall)\b",
            r"\bsystemctl\s+(stop|disable|mask)\b",
            r"shutil\.rmtree\s*\(",
        ]
        .iter()
        .filter_map(|p| RegexBuilder::new(p).case_insensitive(true).build().ok())
        .collect()
    });

    regexes.iter().any(|re| re.is_match(&low))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut stack = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(stack.last(), Some(Component::RootDir)) {
                    stack.pop();
                }
            }
            c => stack.push(c),
        }
    }
    stack.iter().collect()
}

pub fn resolve_target_path(cwd: &str, raw_path: &str) -> PathBuf {
    let p = Path::new(raw_path);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        Path::new(cwd).join(p)
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon;
    }
    if let Some(parent) = abs.parent() {
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            if let Some(name) = abs.file_name() {
                return canon_parent.join(name);
            }
        }
    }
    normalize_lexical(&abs)
}

pub fn is_sensitive_or_outside_workspace(cwd: &str, raw_path: &str, is_write: bool) -> bool {
    if raw_path.trim().is_empty() {
        return false;
    }
    let resolved = resolve_target_path(cwd, raw_path);
    let resolved_str = resolved.display().to_string();

    if resolved_str.contains("/.ssh/")
        || resolved_str.ends_with("/.ssh")
        || resolved_str == "/etc/shadow"
        || resolved_str.ends_with("/.bourn/config.json")
    {
        return true;
    }

    if !is_write {
        return false;
    }

    let sys_tmp = std::env::temp_dir();
    if resolved_str.starts_with("/tmp/") || resolved.starts_with(&sys_tmp) {
        return false;
    }

    let ws = fs::canonicalize(cwd).unwrap_or_else(|_| normalize_lexical(Path::new(cwd)));
    !resolved.starts_with(&ws)
}

#[derive(PartialEq, Eq)]
enum Approval {
    Once,
    Session,
    Denied,
}

fn confirm_action(
    title: &str,
    detail_lines: &[String],
    dangerous: bool,
    interactive: bool,
) -> Approval {
    if !interactive {
        return if dangerous {
            Approval::Denied
        } else {
            Approval::Once
        };
    }
    let border_col = if dangerous { RED } else { AMBER };
    println!();
    println!(
        "{}╭─ {} ──────────────────────────────────────────────{}",
        border_col,
        if dangerous {
            "تحذير إجراء حساس / خارج النطاق"
        } else {
            "طلب موافقة التنفيذ"
        },
        RST
    );
    println!("{}│{}  {}{}{}", border_col, RST, WHITE, title, RST);
    for l in detail_lines {
        println!("{}│{}    {}", border_col, RST, l);
    }
    println!(
        "{}╰────────────────────────────────────────────────────────────────{}",
        border_col, RST
    );
    if dangerous {
        print!("{}[y]{} موافق  {}[n]{} رفض (حساس): ", GREEN, RST, RED, RST);
    } else {
        print!(
            "{}[y]{} موافق  {}[n]{} رفض  {}[a]{} سماح طوال الجلسة: ",
            GREEN, RST, RED, RST, CYAN, RST
        );
    }
    let _ = io::stdout().flush();

    let mut confirm = String::new();
    if io::stdin().read_line(&mut confirm).is_err() || confirm.is_empty() {
        return Approval::Denied;
    }
    match confirm.trim().to_lowercase().as_str() {
        "y" | "yes" | "نعم" => Approval::Once,
        "a" | "always" if !dangerous => Approval::Session,
        _ => Approval::Denied,
    }
}

fn check_permission(
    kind: &str,
    title: &str,
    detail_lines: &[String],
    mode: &mut AutonomyMode,
    dangerous: bool,
    interactive: bool,
) -> bool {
    if *mode == AutonomyMode::Root {
        return true;
    }
    if dangerous {
        return confirm_action(title, detail_lines, true, interactive) != Approval::Denied;
    }
    match *mode {
        AutonomyMode::Supervised => match confirm_action(title, detail_lines, false, interactive) {
            Approval::Once => true,
            Approval::Session => {
                *mode = AutonomyMode::Autonomous;
                println!("{}  ⎿ تم تفعيل السماح للجلسة للأدوات غير الخطرة{}", CYAN, RST);
                true
            }
            Approval::Denied => false,
        },
        AutonomyMode::Hybrid => match kind {
            "read_file"
            | "read_document"
            | "read_skill"
            | "system_info"
            | "list_dir"
            | "search_files"
            | "memory_save"
            | "memory_search"
            | "project_brain_update"
            | "update_steps"
            | "save_checkpoint"
            | "web_search"
            | "http_check"
            | "browser_open"
            | "git_ops_ro"
            | "sqlite_ro"
            | "mcp_ro" => true,
            _ => match confirm_action(title, detail_lines, false, interactive) {
                Approval::Once => true,
                Approval::Session => {
                    *mode = AutonomyMode::Autonomous;
                    println!("{}  ⎿ تم تفعيل السماح للجلسة للأدوات غير الخطرة{}", CYAN, RST);
                    true
                }
                Approval::Denied => false,
            },
        },
        AutonomyMode::Autonomous | AutonomyMode::Root => true,
    }
}

pub fn tool_read_file(
    path: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> (String, String) {
    match fs::read_to_string(path) {
        Ok(content) => {
            let lines: Vec<&str> = content.lines().collect();
            let total = lines.len();
            if total == 0 {
                return ("Empty file (0 lines)".to_string(), "[ملف فارغ]".to_string());
            }
            let s = start_line.unwrap_or(1).max(1);
            if s > total {
                return (
                    format!("Line {} out of range (total {})", s, total),
                    format!("الملف '{}' يحتوي {} سطراً فقط.", path, total),
                );
            }
            let default_e = (s + 199).min(total);
            let e = end_line.unwrap_or(default_e).min(total).max(s);
            let numbered: Vec<String> = lines[s - 1..e]
                .iter()
                .enumerate()
                .map(|(i, l)| format!("{}: {}", s + i, l))
                .collect();
            let shown = numbered.len();
            let summary = format!("Read lines {}-{} of {}", s, e, total);
            let mut body = redact_secrets(&numbered.join("\n"));
            if e < total && end_line.is_none() {
                body.push_str(&format!(
                    "\n\n[... عُرض {} سطراً؛ استخدم start_line/end_line لقراءة البقية حتى {}]",
                    shown, total
                ));
            }
            (summary, body)
        }
        Err(e) => {
            let msg = if let Some(mime) = detect_media_mime(path) {
                format!(
                    "تعذر قراءة الملف '{}' كنص UTF-8 ({}) لأن نوعه '{}'. استخدم الأداة `read_media` لقراءته بالرؤية/الاستماع المباشر.",
                    path, e, mime
                )
            } else {
                format!("تعذر قراءة الملف '{}': {}", path, e)
            };
            (msg.clone(), msg)
        }
    }
}

pub fn tool_write_file(cwd: &str, path: &str, content: &str) -> (String, String) {
    let p = Path::new(path);
    let had_old = p.exists();
    let backed_up = create_file_backup(cwd, p, "write_file").is_some();
    match write_atomic(p, content) {
        Ok(_) => {
            let line_cnt = content.lines().count();
            let summary = if had_old {
                if backed_up {
                    format!("Updated {} ({} lines, backup saved)", path, line_cnt)
                } else {
                    format!("Updated {} ({} lines)", path, line_cnt)
                }
            } else {
                format!("Created {} ({} lines)", path, line_cnt)
            };
            (
                summary,
                format!("تمت كتابة الملف '{}' بنجاح ({} بايت).", path, content.len()),
            )
        }
        Err(e) => {
            let msg = format!("فشل كتابة الملف '{}': {}", path, e);
            (msg.clone(), msg)
        }
    }
}

pub fn tool_edit_file(cwd: &str, path: &str, old_text: &str, new_text: &str) -> (String, String) {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("تعذر قراءة الملف '{}' للتعديل: {}", path, e);
            return (msg.clone(), msg);
        }
    };
    let count = raw.matches(old_text).count();
    if count == 0 {
        let msg = format!("لم يُعثر على النص المطلوب تعديله داخل '{}'.", path);
        return (msg.clone(), msg);
    }
    if count > 1 {
        let msg = format!(
            "النص المطلوب تكرر {} مرات داخل '{}'؛ يرجى تحديد سياق أدق.",
            count, path
        );
        return (msg.clone(), msg);
    }
    let _ = create_file_backup(cwd, Path::new(path), "edit_file");
    let updated = raw.replacen(old_text, new_text, 1);
    match write_atomic(Path::new(path), &updated) {
        Ok(_) => (
            format!(
                "Patched {} (-{} / +{} lines, backup saved)",
                path,
                old_text.lines().count(),
                new_text.lines().count()
            ),
            format!("تم تحديث الجزء المحدد داخل '{}' بنجاح.", path),
        ),
        Err(e) => {
            let msg = format!("فشل حفظ التعديل في '{}': {}", path, e);
            (msg.clone(), msg)
        }
    }
}

pub fn tool_multi_edit(cwd: &str, path: &str, patches: &[EditPatch]) -> (String, String) {
    if patches.is_empty() {
        return (
            "Empty edits".to_string(),
            "يرجى تحديد تعديل واحد على الأقل في edits.".to_string(),
        );
    }
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("تعذر قراءة الملف '{}' للتعديل: {}", path, e);
            return (msg.clone(), msg);
        }
    };

    for (idx, p) in patches.iter().enumerate() {
        let count = raw.matches(&p.old_text).count();
        if count == 0 {
            let msg = format!(
                "لم يُعثر على النص رقم {} داخل '{}'؛ لم يتم تطبيق أي تعديل.",
                idx + 1,
                path
            );
            return (msg.clone(), msg);
        }
        if count > 1 {
            let msg = format!(
                "النص رقم {} تكرر {} مرات داخل '{}'؛ يرجى تحديد سياق أدق.",
                idx + 1,
                count,
                path
            );
            return (msg.clone(), msg);
        }
    }

    let mut updated = raw;
    let mut removed_lines = 0usize;
    let mut added_lines = 0usize;
    for (idx, p) in patches.iter().enumerate() {
        if updated.matches(&p.old_text).count() != 1 {
            let msg = format!(
                "تداخل التعديل رقم {} مع تعديل سابق داخل '{}'؛ أعد المحاولة بنصوص غير متداخلة.",
                idx + 1,
                path
            );
            return (msg.clone(), msg);
        }
        removed_lines += p.old_text.lines().count();
        added_lines += p.new_text.lines().count();
        updated = updated.replacen(&p.old_text, &p.new_text, 1);
    }

    let _ = create_file_backup(cwd, Path::new(path), "multi_edit");
    match write_atomic(Path::new(path), &updated) {
        Ok(_) => (
            format!(
                "Multi-patched {} ({} edits, -{} / +{} lines, backup saved)",
                path,
                patches.len(),
                removed_lines,
                added_lines
            ),
            format!("تم تطبيق {} تعديلات متفرقة داخل '{}' بنجاح.", patches.len(), path),
        ),
        Err(e) => {
            let msg = format!("فشل حفظ التعديلات في '{}': {}", path, e);
            (msg.clone(), msg)
        }
    }
}

pub fn tool_delete_file(cwd: &str, path: &str) -> (String, String) {
    let p = Path::new(path);
    if !p.exists() {
        let msg = format!("الملف '{}' غير موجود.", path);
        return (msg.clone(), msg);
    }
    if p.is_dir() {
        let msg = format!(
            "'{}' مجلد وليس ملفاً؛ استخدم execute لحذف المجلدات عند الحاجة.",
            path
        );
        return (msg.clone(), msg);
    }
    let _ = create_file_backup(cwd, p, "delete_file");
    match fs::remove_file(p) {
        Ok(_) => (
            format!("Deleted {} (backup saved)", path),
            format!("تم حذف الملف '{}' مع حفظ نسخة احتياطية.", path),
        ),
        Err(e) => {
            let msg = format!("فشل حذف الملف '{}': {}", path, e);
            (msg.clone(), msg)
        }
    }
}

pub fn tool_move_file(cwd: &str, src: &str, dst: &str) -> (String, String) {
    let sp = Path::new(src);
    let dp = Path::new(dst);
    if !sp.exists() {
        let msg = format!("المصدر '{}' غير موجود.", src);
        return (msg.clone(), msg);
    }
    if let Some(parent) = dp.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    if sp.is_file() {
        let _ = create_file_backup(cwd, sp, "move_file");
    }
    let res = fs::rename(sp, dp).or_else(|_| {
        fs::copy(sp, dp)?;
        fs::remove_file(sp)
    });
    match res {
        Ok(_) => (
            format!("Moved {} -> {}", src, dst),
            format!("تم نقل '{}' إلى '{}' بنجاح.", src, dst),
        ),
        Err(e) => {
            let msg = format!("فشل نقل '{}' إلى '{}': {}", src, dst, e);
            (msg.clone(), msg)
        }
    }
}

pub fn tool_list_dir(path: &str) -> (String, String) {
    let target = if path.trim().is_empty() { "." } else { path };
    match fs::read_dir(target) {
        Ok(entries) => {
            let mut items: Vec<String> = Vec::new();
            for e in entries.flatten().take(200) {
                let p = e.path();
                let kind = if p.is_dir() { "DIR " } else { "FILE" };
                let name = e.file_name().to_string_lossy().to_string();
                items.push(format!("[{}] {}", kind, name));
            }
            items.sort();
            if items.is_empty() {
                ("Empty directory".to_string(), "المجلد فارغ.".to_string())
            } else {
                let cnt = items.len();
                (format!("Listed {} entries", cnt), items.join("\n"))
            }
        }
        Err(e) => {
            let msg = format!("تعذر قراءة المجلد '{}': {}", target, e);
            (msg.clone(), msg)
        }
    }
}

enum SearchMatcher {
    Re(Regex),
    Literal(String),
}

impl SearchMatcher {
    fn is_match(&self, text: &str) -> bool {
        match self {
            SearchMatcher::Re(re) => re.is_match(text),
            SearchMatcher::Literal(lit) => text.to_lowercase().contains(lit),
        }
    }
}

fn matches_ext_filter(p: &Path, filter: Option<&str>) -> bool {
    let Some(f) = filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let clean = f.trim_start_matches('*').trim_start_matches('.').to_lowercase();
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase() == clean)
        .unwrap_or_else(|| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.to_lowercase().contains(&clean))
                .unwrap_or(false)
        })
}

fn search_single_file(
    p: &Path,
    matcher: &SearchMatcher,
    ext_filter: Option<&str>,
    out: &mut Vec<String>,
) {
    if !matches_ext_filter(p, ext_filter) {
        return;
    }
    if let Some(fname) = p.file_name().and_then(|n| n.to_str()) {
        if matcher.is_match(fname) {
            out.push(format!("{}:1: [filename match]", p.display()));
            if out.len() >= 80 {
                return;
            }
        }
    }
    if fs::metadata(p).map(|m| m.len() > 768_000).unwrap_or(true) {
        return;
    }
    if let Ok(txt) = fs::read_to_string(p) {
        for (idx, line) in txt.lines().enumerate() {
            if matcher.is_match(line) {
                out.push(format!(
                    "{}:{}: {}",
                    p.display(),
                    idx + 1,
                    redact_secrets(line.trim())
                ));
                if out.len() >= 80 {
                    break;
                }
            }
        }
    }
}

fn walk_search(
    dir: &Path,
    matcher: &SearchMatcher,
    ext_filter: Option<&str>,
    out: &mut Vec<String>,
) {
    if out.len() >= 80 {
        return;
    }
    if dir.is_file() {
        search_single_file(dir, matcher, ext_filter, out);
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        if out.len() >= 80 {
            break;
        }
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if p.is_dir() {
            if name.starts_with('.')
                || name.starts_with("venv")
                || matches!(
                    name.as_str(),
                    "target"
                        | "node_modules"
                        | "__pycache__"
                        | "uploads"
                        | "build"
                        | "dist"
                        | "downloads"
                )
            {
                continue;
            }
            walk_search(&p, matcher, ext_filter, out);
        } else {
            search_single_file(&p, matcher, ext_filter, out);
        }
    }
}

pub fn tool_search_files(path: &str, pattern: &str, ext_filter: Option<&str>) -> (String, String) {
    let root = if path.trim().is_empty() { "." } else { path };
    let raw_pat = pattern.trim();
    if raw_pat.is_empty() {
        return ("Empty query".to_string(), "يرجى تحديد نص البحث.".to_string());
    }
    let matcher = match RegexBuilder::new(raw_pat).case_insensitive(true).build() {
        Ok(re) => SearchMatcher::Re(re),
        Err(_) => SearchMatcher::Literal(raw_pat.to_lowercase()),
    };
    let mut hits = Vec::new();
    walk_search(Path::new(root), &matcher, ext_filter, &mut hits);
    if hits.is_empty() {
        let msg = format!("لا توجد نتائج لـ '{}' داخل '{}'.", pattern, root);
        ("0 matches".to_string(), msg)
    } else {
        (format!("Found {} matches", hits.len()), hits.join("\n"))
    }
}

async fn run_shell_command_stream(cwd: &str, cmd: &str, timeout_secs: u64) -> (String, String) {
    let mut command = if cfg!(target_os = "windows") {
        let mut c = TokioCommand::new("cmd");
        c.args(["/C", cmd]);
        c
    } else {
        let mut c = TokioCommand::new("sh");
        c.args(["-c", cmd]);
        c
    };
    command
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match command.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            let msg = format!("فشل تشغيل العملية: {}", e);
            return (msg.clone(), msg);
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let is_tty = io::stdout().is_terminal();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(bool, String)>();
    if let Some(out) = stdout {
        let tx_out = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx_out.send((false, line));
            }
        });
    }
    if let Some(err) = stderr {
        let tx_err = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx_err.send((true, line));
            }
        });
    }
    drop(tx);

    let mut out_lines = Vec::new();
    let mut err_lines = Vec::new();
    let mut streamed_preview = 0usize;
    let mut total_lines = 0usize;
    let t_start = std::time::Instant::now();

    let work = async {
        while let Some((is_err, line)) = rx.recv().await {
            let safe_line = redact_secrets(&line);
            total_lines += 1;
            if is_tty {
                if streamed_preview < 18 {
                    let preview: String = safe_line.chars().take(140).collect();
                    println!("  {}│{} {}{}{}", DIM, RST, DIM, preview, RST);
                    streamed_preview += 1;
                } else if total_lines % 10 == 0 {
                    print!(
                        "\r\x1b[2K  {}⏳ جاري التنفيذ... ({} سطر • {:.1}s){}",
                        DIM,
                        total_lines,
                        t_start.elapsed().as_secs_f32(),
                        RST
                    );
                    let _ = io::stdout().flush();
                }
            }
            if is_err {
                err_lines.push(safe_line);
            } else {
                out_lines.push(safe_line);
            }
        }
        if is_tty && total_lines > 18 {
            print!("\r\x1b[2K");
            let _ = io::stdout().flush();
        }
        child.wait().await
    };

    match timeout(Duration::from_secs(timeout_secs), work).await {
        Ok(Ok(status)) => {
            let mut combined = String::new();
            if !out_lines.is_empty() {
                combined.push_str(&out_lines.join("\n"));
            }
            if !err_lines.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str("stderr: ");
                combined.push_str(&err_lines.join("\n"));
            }
            let code_str = format!("{}", status);
            if combined.trim().is_empty() {
                (
                    format!("Done ({})", code_str),
                    format!("تم تنفيذ الأمر بنجاح ({}) دون مخرجات.", code_str),
                )
            } else {
                let first_line: String = combined.lines().next().unwrap_or("").chars().take(80).collect();
                let char_len = combined.chars().count();
                let body = if char_len > 16_000 {
                    let log_path = bourn_home_dir()
                        .join("logs")
                        .join(format!("cmd_{}.log", now_epoch()));
                    let _ = write_atomic(&log_path, &combined);
                    let head: String = combined.chars().take(3_500).collect();
                    let tail: String = combined.chars().skip(char_len.saturating_sub(12_000)).collect();
                    format!(
                        "{}\n\n[... تم حفظ اللوق الكامل ({} حرف) في: {} — آخر 12000 حرف أدناه ...]\n\n{}",
                        head,
                        char_len,
                        log_path.display(),
                        tail
                    )
                } else {
                    combined
                };
                (format!("{} • {}", code_str, first_line), body)
            }
        }
        Ok(Err(e)) => {
            let msg = format!("فشل انتظار العملية: {}", e);
            (msg.clone(), msg)
        }
        Err(_) => {
            let _ = child.kill().await;
            let partial = out_lines
                .into_iter()
                .chain(err_lines)
                .collect::<Vec<_>>()
                .join("\n");
            let msg = format!(
                "انتهت مهلة التنفيذ ({}s) وأُوقفت العملية.\nآخر المخرجات:\n{}",
                timeout_secs,
                partial.chars().take(4000).collect::<String>()
            );
            (format!("Timed out ({}s)", timeout_secs), msg)
        }
    }
}

async fn tool_run_background(cwd: &str, cmd: &str) -> (String, String) {
    let log_file = std::env::temp_dir()
        .join(format!("bourn_bg_{}.log", now_epoch()))
        .to_string_lossy()
        .to_string();
    if cfg!(target_os = "windows") {
        let res = Command::new("cmd").args(["/C", "start", "/B", cmd]).spawn();
        return match res {
            Ok(child) => {
                let msg = format!("Launched Windows background PID={}", child.id());
                (msg.clone(), msg)
            }
            Err(e) => {
                let msg = format!("فشل تشغيل العملية بالخلفية: {}", e);
                (msg.clone(), msg)
            }
        };
    }

    let wrapper = format!(
        "cd {} && nohup sh -c {} > {} 2>&1 < /dev/null & echo $!",
        serde_json::to_string(cwd).unwrap_or_else(|_| ".".to_string()),
        serde_json::to_string(cmd).unwrap_or_else(|_| format!("'{}'", cmd)),
        log_file
    );
    let spawn_out = Command::new("sh").args(["-c", &wrapper]).output();
    let pid = match spawn_out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Err(e) => {
            let msg = format!("فشل إطلاق عملية الخلفية: {}", e);
            return (msg.clone(), msg);
        }
    };

    tokio::time::sleep(Duration::from_millis(900)).await;
    let alive = is_pid_alive(&pid);
    let log_tail = fs::read_to_string(&log_file)
        .unwrap_or_default()
        .lines()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");

    let status_lbl = if alive { "ALIVE" } else { "EXITED" };
    if alive && !pid.is_empty() {
        record_bg_service(cwd, cmd, &pid, &log_file);
    }
    let summary = format!("PID {} ({}) • log: {}", pid, status_lbl, log_file);
    let body = redact_secrets(&format!(
        "Background status: {}\nPID: {}\nLog file: {}\nLog tail:\n{}",
        status_lbl,
        pid,
        log_file,
        if log_tail.is_empty() { "[empty]" } else { &log_tail }
    ));
    (summary, body)
}

pub fn tool_run_freehand(
    cwd: &str,
    task: &str,
    model: Option<&str>,
    continue_session: bool,
) -> (String, String) {
    let bin = if Path::new("/usr/local/bin/freehand").exists() {
        "/usr/local/bin/freehand"
    } else {
        "freehand"
    };
    let mut cmd = Command::new(bin);
    cmd.current_dir(cwd);
    if continue_session {
        cmd.arg("-c");
    }
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--model").arg(m);
    }
    cmd.arg("-p").arg(task);
    match cmd.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let combined = if !stdout.is_empty() {
                stdout
            } else if !stderr.is_empty() {
                stderr
            } else {
                format!("انتهى FreeHand برمز خروج {:?}", out.status.code())
            };
            let ok = out.status.success();
            let summary = if ok {
                format!("FreeHand OK ({} chars)", combined.chars().count())
            } else {
                format!("FreeHand exit {:?}", out.status.code())
            };
            (summary, redact_secrets(&combined))
        }
        Err(e) => {
            let msg = format!("تعذر تشغيل FreeHand: {}", e);
            ("FreeHand spawn error".to_string(), msg)
        }
    }
}

pub fn tool_manage_background(cwd: &str, cmd: &str) -> (String, String) {
    let trimmed = cmd.trim();
    let st = load_active_state(cwd);

    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
        if st.bg_services.is_empty() {
            return (
                "No background services".to_string(),
                "لا توجد خدمات خلفية مسجلة لهذا المشروع.".to_string(),
            );
        }
        let lines: Vec<String> = st
            .bg_services
            .iter()
            .map(|bg| {
                let alive = is_pid_alive(&bg.pid);
                format!(
                    "[{} | PID {}] {} (log: {})",
                    if alive { "ALIVE" } else { "STOPPED" },
                    bg.pid,
                    bg.cmd,
                    bg.log_file
                )
            })
            .collect();
        return (
            format!("{} services listed", lines.len()),
            lines.join("\n"),
        );
    }

    if let Some(pid) = trimmed.strip_prefix("logs:") {
        let pid = pid.trim();
        if let Some(rec) = st.bg_services.iter().find(|s| s.pid == pid) {
            let raw = fs::read_to_string(&rec.log_file).unwrap_or_default();
            let tail: Vec<&str> = raw.lines().rev().take(60).collect();
            let body: String = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
            return (
                format!("Logs PID {}", pid),
                if body.is_empty() {
                    "[ملف اللوق فارغ]".to_string()
                } else {
                    redact_secrets(&body)
                },
            );
        }
        return (
            "PID not found".to_string(),
            format!("لم يُعثر على خدمة مسجلة بـ PID={}.", pid),
        );
    }

    if let Some(pid) = trimmed.strip_prefix("stop:") {
        let pid = pid.trim();
        if !pid.chars().all(|c| c.is_ascii_digit()) || pid.is_empty() {
            return ("Invalid PID".to_string(), "رقم PID غير صالح.".to_string());
        }
        let ok = Command::new("sh")
            .args([
                "-c",
                &format!(
                    "pkill -TERM -P {p} 2>/dev/null || true; kill -TERM {p} 2>/dev/null",
                    p = pid
                ),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        return if ok {
            (
                format!("Stopped PID {}", pid),
                format!("تم إيقاف العملية PID={} والعمليات الفرعية التابعة لها.", pid),
            )
        } else {
            (
                format!("Stop failed PID {}", pid),
                format!("تعذر إيقاف PID={} (ربما توقفت مسبقاً).", pid),
            )
        };
    }

    (
        "Unknown bg command".to_string(),
        "الأوامر المدعومة لـ manage_background هي: list أو logs:<pid> أو stop:<pid>".to_string(),
    )
}

async fn tool_http_check(client: &Client, url: &str) -> (String, String) {
    match client.get(url).timeout(Duration::from_secs(20)).send().await {
        Ok(resp) => {
            let status = resp.status();
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-")
                .to_string();
            let txt = resp.text().await.unwrap_or_default();
            let snippet: String = redact_secrets(&txt).chars().take(10_000).collect();
            let summary = format!("HTTP {} • {} ({} bytes)", status.as_u16(), ct, txt.len());
            let body = format!(
                "URL: {}\nStatus: {}\nContent-Type: {}\nBody preview:\n{}",
                url, status, ct, snippet
            );
            (summary, body)
        }
        Err(e) => {
            let msg = format!("تعذر الاتصال بـ '{}': {}", url, e);
            (msg.clone(), msg)
        }
    }
}

async fn tool_browser_open(
    client: &Client,
    url: &str,
    screenshot_path: Option<&str>,
) -> (String, String) {
    let bins = ["google-chrome", "chromium", "chromium-browser"];
    for bin in bins {
        if let Some(shot) = screenshot_path.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = Command::new(bin)
                .args([
                    "--headless",
                    "--no-sandbox",
                    "--disable-gpu",
                    "--window-size=1280,800",
                    &format!("--screenshot={}", shot),
                    "--virtual-time-budget=5000",
                    url,
                ])
                .output();
        }
        if let Ok(out) = Command::new(bin)
            .args([
                "--headless",
                "--no-sandbox",
                "--disable-gpu",
                "--dump-dom",
                "--virtual-time-budget=5000",
                url,
            ])
            .output()
        {
            if out.status.success() {
                let dom = String::from_utf8_lossy(&out.stdout).to_string();
                let preview: String = redact_secrets(&dom).chars().take(10_000).collect();
                let shot_note = screenshot_path
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && Path::new(s).exists())
                    .map(|s| format!("\nScreenshot saved: {}", s))
                    .unwrap_or_default();
                let summary = format!("{} DOM ({} chars)", bin, dom.len());
                let body = format!(
                    "Browser: {}\nURL: {}{}\nRendered DOM preview:\n{}",
                    bin, url, shot_note, preview
                );
                return (summary, body);
            }
        }
    }
    let (http_sum, http_body) = tool_http_check(client, url).await;
    (
        format!("HTTP fallback ({})", http_sum),
        format!(
            "ملاحظة: لم يُعثر على متصفح Chromium/Chrome مثبت، تم الفحص عبر HTTP:\n{}",
            http_body
        ),
    )
}

async fn tool_browser_interact(cwd: &str, args: &Value) -> (String, String) {
    let url = arg_str(args, "url").trim().to_string();
    if url.is_empty() {
        return ("Missing url".to_string(), "يرجى تحديد الرابط في url.".to_string());
    }
    let actions_json = args
        .get("actions")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()))
        .to_string();
    let shot_path = args
        .get("screenshot_path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            std::env::temp_dir()
                .join("bourn_browser_interact.png")
                .to_string_lossy()
                .to_string()
        });
    let download_dir = args
        .get("download_dir")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| cwd.to_string());
    let capture_net = args
        .get("capture_network")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let py_script = r#"
import json, os, sys
from playwright.sync_api import sync_playwright

url = os.environ["MQ_BI_URL"]
actions = json.loads(os.environ.get("MQ_BI_ACTIONS", "[]"))
shot = os.environ.get("MQ_BI_SHOT", "")
dl_dir = os.environ.get("MQ_BI_DL", "/tmp")
cap_net = os.environ.get("MQ_BI_NET", "1") == "1"
os.makedirs(dl_dir, exist_ok=True)

net_logs = []
downloads = []
action_logs = []

with sync_playwright() as p:
    launch_kw = {"headless": True, "args": ["--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage"]}
    for candidate in ("/usr/bin/chromium-browser", "/usr/bin/chromium", "/usr/bin/google-chrome"):
        if os.path.exists(candidate):
            launch_kw["executable_path"] = candidate
            break
    browser = p.chromium.launch(**launch_kw)
    ctx = browser.new_context(accept_downloads=True, viewport={"width": 1280, "height": 840})
    page = ctx.new_page()

    if cap_net:
        def on_resp(resp):
            try:
                rt = resp.request.resource_type
                if rt in ("xhr", "fetch") or "/api" in resp.url:
                    snippet = ""
                    try:
                        ct = (resp.headers.get("content-type") or "").lower()
                        if "json" in ct or "text" in ct:
                            snippet = resp.text()[:220].replace("\n", " ")
                    except Exception:
                        pass
                    net_logs.append(f"{resp.request.method} {resp.status} {resp.url}" + (f" -> {snippet}" if snippet else ""))
            except Exception:
                pass
        page.on("response", on_resp)

    def on_dl(dl):
        try:
            outp = os.path.join(dl_dir, dl.suggested_filename or "download.bin")
            dl.save_as(outp)
            downloads.append(outp)
        except Exception as e:
            downloads.append(f"download_err:{e}")
    page.on("download", on_dl)

    page.goto(url, wait_until="domcontentloaded", timeout=35000)
    try:
        page.wait_for_load_state("networkidle", timeout=8000)
    except Exception:
        pass

    for idx, act in enumerate(actions):
        t = str(act.get("type", "")).strip().lower()
        sel = str(act.get("selector", "")).strip()
        val = str(act.get("value", ""))
        path = str(act.get("path", "")).strip()
        js = str(act.get("js", ""))
        ms = int(act.get("ms") or 3000)
        try:
            if t == "wait":
                page.wait_for_timeout(min(ms, 30000))
                action_logs.append(f"[{idx}] wait {ms}ms OK")
            elif t == "wait_selector":
                page.wait_for_selector(sel, timeout=min(ms, 30000))
                action_logs.append(f"[{idx}] wait_selector({sel}) OK")
            elif t == "click":
                page.locator(sel).first.click(timeout=min(ms, 20000))
                action_logs.append(f"[{idx}] click({sel}) OK")
            elif t == "fill":
                page.locator(sel).first.fill(val, timeout=min(ms, 15000))
                action_logs.append(f"[{idx}] fill({sel}) OK")
            elif t == "press":
                if sel:
                    page.locator(sel).first.press(val or "Enter", timeout=10000)
                else:
                    page.keyboard.press(val or "Enter")
                action_logs.append(f"[{idx}] press({val}) OK")
            elif t == "upload":
                target_sel = sel or "input[type=file]"
                loc = page.locator(target_sel).first
                tag = ""
                try:
                    tag = loc.evaluate("el => el.tagName")
                except Exception:
                    pass
                if tag == "INPUT":
                    loc.set_input_files(path, timeout=15000)
                else:
                    with page.expect_file_chooser(timeout=10000) as fc_info:
                        loc.click(timeout=10000)
                    fc_info.value.set_files(path)
                action_logs.append(f"[{idx}] upload({target_sel}, {path}) OK")
            elif t == "eval":
                res = page.evaluate(js)
                action_logs.append(f"[{idx}] eval -> {str(res)[:500]}")
            else:
                action_logs.append(f"[{idx}] unknown action type: {t}")
        except Exception as e:
            action_logs.append(f"[{idx}] {t} FAILED: {e}")

    if shot:
        try:
            os.makedirs(os.path.dirname(shot) or ".", exist_ok=True)
            page.screenshot(path=shot, full_page=False)
        except Exception as e:
            action_logs.append(f"screenshot_err: {e}")

    elems = page.evaluate("""() => {
        const out = [];
        document.querySelectorAll('button, a[href], input, select, textarea').forEach((el, i) => {
            if (out.length >= 35) return;
            const tag = el.tagName.toLowerCase();
            const type = el.getAttribute('type') || '';
            const id = el.id ? '#' + el.id : '';
            const name = el.getAttribute('name') ? `[name=${el.getAttribute('name')}]` : '';
            const txt = (el.innerText || el.getAttribute('placeholder') || el.getAttribute('aria-label') || '').trim().slice(0, 60).replace(/\\s+/g, ' ');
            const href = tag === 'a' ? (el.getAttribute('href') || '').slice(0, 80) : '';
            out.push(`${tag}${type ? '['+type+']' : ''}${id}${name}: ${txt}${href ? ' -> '+href : ''}`);
        });
        return out;
    }""")
    body_txt = (page.evaluate("() => document.body ? document.body.innerText : ''") or "")[:4000]
    title = page.title()
    final_url = page.url
    browser.close()

print(json.dumps({
    "url": final_url,
    "title": title,
    "actions": action_logs,
    "downloads": downloads,
    "screenshot": shot if os.path.exists(shot) else "",
    "elements": elems,
    "network": net_logs[:35],
    "text": body_txt
}, ensure_ascii=False))
"#;

    let py_bin = std::env::var("BOURN_PYTHON")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "python3".to_string());
    let res = tokio::task::spawn_blocking(move || {
        Command::new(&py_bin)
            .arg("-c")
            .arg(py_script)
            .env("MQ_BI_URL", &url)
            .env("MQ_BI_ACTIONS", &actions_json)
            .env("MQ_BI_SHOT", &shot_path)
            .env("MQ_BI_DL", &download_dir)
            .env("MQ_BI_NET", if capture_net { "1" } else { "0" })
            .output()
    })
    .await;

    match res {
        Ok(Ok(out)) if out.status.success() => {
            let raw = String::from_utf8_lossy(&out.stdout).to_string();
            if let Ok(j) = serde_json::from_str::<Value>(&raw) {
                let title = j["title"].as_str().unwrap_or("");
                let final_url = j["url"].as_str().unwrap_or("");
                let shot = j["screenshot"].as_str().unwrap_or("");
                let acts = j["actions"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default();
                let dls = j["downloads"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default();
                let elems = j["elements"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default();
                let nets = j["network"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default();
                let body_txt = j["text"].as_str().unwrap_or("");
                let net_cnt = j["network"].as_array().map(|a| a.len()).unwrap_or(0);
                let summary = format!("Playwright OK ({} net reqs)", net_cnt);
                let body = format!(
                    "URL: {}\nTitle: {}\nScreenshot: {}\n\n[Actions]\n{}\n\n[Downloads]\n{}\n\n[Interactive Elements]\n{}\n\n[Network XHR/Fetch]\n{}\n\n[Visible Text]\n{}",
                    final_url,
                    title,
                    if shot.is_empty() { "none" } else { shot },
                    if acts.is_empty() { "(none)" } else { &acts },
                    if dls.is_empty() { "(none)" } else { &dls },
                    if elems.is_empty() { "(none)" } else { &elems },
                    if nets.is_empty() { "(none)" } else { &nets },
                    redact_secrets(body_txt),
                );
                (summary, body)
            } else {
                ("Playwright raw output".to_string(), redact_secrets(&raw))
            }
        }
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr).to_string();
            let msg = format!("تعذر تشغيل browser_interact: {}", err.chars().take(1200).collect::<String>());
            ("Playwright failed".to_string(), msg)
        }
        Ok(Err(e)) => {
            let msg = format!("تعذر تشغيل Python Playwright: {}", e);
            ("Playwright spawn error".to_string(), msg)
        }
        Err(e) => {
            let msg = format!("تعذر انتظار Playwright: {}", e);
            ("Playwright join error".to_string(), msg)
        }
    }
}

async fn tool_web_search(client: &Client, query: &str) -> (String, String) {
    let q = query.trim();
    if q.is_empty() {
        return ("Empty query".to_string(), "يرجى تحديد عبارة البحث.".to_string());
    }
    let resp = client
        .get("https://html.duckduckgo.com/html/")
        .query(&[("q", q)])
        .header("User-Agent", "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36")
        .timeout(Duration::from_secs(15))
        .send()
        .await;

    let html = match resp {
        Ok(r) => r.text().await.unwrap_or_default(),
        Err(e) => {
            let msg = format!("تعذر البحث عبر الويب: {}", e);
            return (msg.clone(), msg);
        }
    };

    static RE_LINK: OnceLock<Regex> = OnceLock::new();
    let re = RE_LINK.get_or_init(|| {
        Regex::new(r#"(?s)<a[^>]*class="result__a"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).unwrap()
    });
    static RE_TAG: OnceLock<Regex> = OnceLock::new();
    let re_tag = RE_TAG.get_or_init(|| Regex::new(r"<[^>]+>").unwrap());

    let mut results = Vec::new();
    for cap in re.captures_iter(&html).take(8) {
        let href = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let raw_title = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let title = re_tag.replace_all(raw_title, "").trim().to_string();
        if !title.is_empty() && !href.is_empty() {
            results.push(format!("- {} ({})", title, href));
        }
    }
    if results.is_empty() {
        (
            "0 web results".to_string(),
            format!("لم تُستخرج نتائج واضحة لـ '{}'.", q),
        )
    } else {
        (
            format!("{} results", results.len()),
            results.join("\n"),
        )
    }
}

fn tool_ask_user(question: &str, choices: Option<&str>, interactive: bool) -> (String, String) {
    if !interactive {
        return (
            "Non-interactive mode".to_string(),
            "الوضع غير التفاعلي مفعّل؛ لا يمكن سؤال المستخدم، اتخذ أنسب قرار هندسي وأكمل."
                .to_string(),
        );
    }
    println!(
        "\n{}╭─ سؤال من الوكيل ────────────────────────────────────────────{}",
        CYAN, RST
    );
    println!("{}│{}  {}{}{}", CYAN, RST, WHITE, question, RST);
    if let Some(c) = choices.map(str::trim).filter(|s| !s.is_empty()) {
        println!("{}│{}  {}خيارات:{} {}", CYAN, RST, DIM, RST, c);
    }
    println!(
        "{}╰────────────────────────────────────────────────────────────────{}",
        CYAN, RST
    );
    print!("{}إجابتك:{} ", GREEN, RST);
    let _ = io::stdout().flush();
    let mut ans = String::new();
    if io::stdin().read_line(&mut ans).is_err() || ans.trim().is_empty() {
        return (
            "No answer".to_string(),
            "لم يكتب المستخدم إجابة؛ تصرف وفق أفضل افتراض معماري.".to_string(),
        );
    }
    let reply = ans.trim().to_string();
    (
        format!("User answered ({} chars)", reply.len()),
        format!("إجابة المستخدم: {}", reply),
    )
}

fn arg_str<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

fn arg_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(|v| v.as_u64()).map(|n| n as usize)
}

pub async fn execute_tool_call_rich(
    client: &Client,
    cwd: &str,
    call: &ToolCall,
    mode: &mut AutonomyMode,
    default_timeout_secs: u64,
    interactive: bool,
    last_steps: &mut Option<Vec<StepItem>>,
) -> (String, Vec<Value>) {
    if call.name == "read_media" {
        let path = arg_str(&call.args, "path");
        let role = "Master";
        let sensitive = is_sensitive_or_outside_workspace(cwd, path, false);
        if !check_permission(
            "read_media",
            &format!("ReadMedia({})", path),
            &[],
            mode,
            sensitive,
            interactive,
        ) {
            append_audit("read_media", role, path, "denied");
            print_tool_card("Media", path, "Denied by user", true);
            return ("رفض المستخدم قراءة ملف الوسائط.".to_string(), Vec::new());
        }
        append_audit("read_media", role, path, "executed");
        return match build_media_inline_part(path) {
            Ok((mime, part, size)) => {
                let summary = format!("{} ({:.1} KB)", mime, size as f64 / 1024.0);
                print_tool_card("Media", path, &summary, false);
                (
                    format!("تم تحميل ملف الوسائط '{}' بنجاح ({}).", path, summary),
                    vec![part],
                )
            }
            Err(err_msg) => {
                print_tool_card("Media", path, "Failed", true);
                (err_msg, Vec::new())
            }
        };
    }

    let out = execute_tool_call(
        client,
        cwd,
        call,
        mode,
        default_timeout_secs,
        interactive,
        last_steps,
    )
    .await;
    (out, Vec::new())
}

pub async fn execute_tool_call(
    client: &Client,
    cwd: &str,
    call: &ToolCall,
    mode: &mut AutonomyMode,
    default_timeout_secs: u64,
    interactive: bool,
    last_steps: &mut Option<Vec<StepItem>>,
) -> String {
    let name = call.name.as_str();
    let args = &call.args;
    let role = "Master";

    match name {
        "read_file" => {
            let path = arg_str(args, "path");
            let start_line = arg_usize(args, "start_line");
            let end_line = arg_usize(args, "end_line");
            let sensitive = is_sensitive_or_outside_workspace(cwd, path, false);
            if !check_permission(
                "read_file",
                &format!("Read({})", path),
                &[],
                mode,
                sensitive,
                interactive,
            ) {
                append_audit(name, role, path, "denied");
                print_tool_card("Read", path, "Denied by user", true);
                return "رفض المستخدم قراءة الملف.".to_string();
            }
            append_audit(name, role, path, "executed");
            let (summary, body) = tool_read_file(path, start_line, end_line);
            let label = match (start_line, end_line) {
                (Some(s), Some(e)) => format!("{}#L{}-L{}", path, s, e),
                (Some(s), None) => format!("{}#L{}+", path, s),
                _ => path.to_string(),
            };
            print_tool_card("Read", &label, &summary, body.starts_with("تعذر"));
            body
        }
        "list_dir" => {
            let path = {
                let p = arg_str(args, "path");
                if p.trim().is_empty() { "." } else { p }
            };
            append_audit(name, role, path, "executed");
            let (summary, body) = tool_list_dir(path);
            print_tool_card("List", path, &summary, body.starts_with("تعذر"));
            body
        }
        "search_files" => {
            let path = {
                let p = arg_str(args, "path");
                if p.trim().is_empty() { "." } else { p }
            };
            let pat = arg_str(args, "pattern");
            let ext = args.get("ext_filter").and_then(|v| v.as_str());
            append_audit(name, role, &format!("{}:{}", path, pat), "executed");
            let (summary, body) = tool_search_files(path, pat, ext);
            print_tool_card(
                "Search",
                &format!("\"{}\" in {}", pat, path),
                &summary,
                false,
            );
            body
        }
        "write_file" => {
            let path = arg_str(args, "path");
            let content = arg_str(args, "content");
            let outside = is_sensitive_or_outside_workspace(cwd, path, true);
            let mut detail = vec![format!(
                "{} bytes ({} lines)",
                content.len(),
                content.lines().count()
            )];
            if outside {
                detail.push(format!("{}تنبيه: المسار خارج مجلد المشروع!{}", RED, RST));
            }
            if !check_permission(
                "write_file",
                &format!("Write({})", path),
                &detail,
                mode,
                outside,
                interactive,
            ) {
                append_audit(name, role, path, "denied");
                print_tool_card("Write", path, "Denied by user", true);
                return "رفض المستخدم كتابة الملف.".to_string();
            }
            append_audit(name, role, path, "executed");
            let (summary, body) = tool_write_file(cwd, path, content);
            let failed = body.starts_with("فشل");
            if !failed {
                record_touched_file(cwd, path);
            }
            print_tool_card("Write", path, &summary, failed);
            body
        }
        "edit_file" => {
            let path = arg_str(args, "path");
            let old_t = arg_str(args, "old_text");
            let new_t = arg_str(args, "new_text");
            let outside = is_sensitive_or_outside_workspace(cwd, path, true);
            let mut diff_lines: Vec<String> = Vec::new();
            for l in old_t.lines().take(5) {
                diff_lines.push(format!("{}- {}{}", RED, l, RST));
            }
            for l in new_t.lines().take(5) {
                diff_lines.push(format!("{}+ {}{}", GREEN, l, RST));
            }
            if outside {
                diff_lines.push(format!("{}تنبيه: المسار خارج مجلد المشروع!{}", RED, RST));
            }
            if !check_permission(
                "edit_file",
                &format!("Edit({})", path),
                &diff_lines,
                mode,
                outside,
                interactive,
            ) {
                append_audit(name, role, path, "denied");
                print_tool_card("Edit", path, "Denied by user", true);
                return "رفض المستخدم تعديل الملف.".to_string();
            }
            append_audit(name, role, path, "executed");
            let (summary, body) = tool_edit_file(cwd, path, old_t, new_t);
            let is_err =
                body.starts_with("تعذر") || body.starts_with("لم") || body.starts_with("فشل");
            if !is_err {
                record_touched_file(cwd, path);
            }
            print_tool_card("Edit", path, &summary, is_err);
            body
        }
        "multi_edit" => {
            let path = arg_str(args, "path");
            let patches: Vec<EditPatch> = args
                .get("edits")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let outside = is_sensitive_or_outside_workspace(cwd, path, true);
            let mut detail = vec![format!("{} patches in {}", patches.len(), path)];
            if outside {
                detail.push(format!("{}تنبيه: المسار خارج مجلد المشروع!{}", RED, RST));
            }
            if !check_permission(
                "multi_edit",
                &format!("MultiEdit({})", path),
                &detail,
                mode,
                outside,
                interactive,
            ) {
                append_audit(name, role, path, "denied");
                print_tool_card("MultiEdit", path, "Denied by user", true);
                return "رفض المستخدم التعديلات المتعددة.".to_string();
            }
            append_audit(name, role, path, "executed");
            let (summary, body) = tool_multi_edit(cwd, path, &patches);
            let is_err = body.starts_with("تعذر")
                || body.starts_with("لم")
                || body.starts_with("فشل")
                || body.starts_with("تداخل")
                || body.contains("تكرر")
                || body.starts_with("يرجى");
            if !is_err {
                record_touched_file(cwd, path);
            }
            print_tool_card("MultiEdit", path, &summary, is_err);
            body
        }
        "delete_file" => {
            let path = arg_str(args, "path");
            let outside = is_sensitive_or_outside_workspace(cwd, path, true);
            let detail = vec![format!("سيُحذف '{}' مع نسخة احتياطية.", path)];
            if !check_permission(
                "delete_file",
                &format!("Delete({})", path),
                &detail,
                mode,
                outside,
                interactive,
            ) {
                append_audit(name, role, path, "denied");
                print_tool_card("Delete", path, "Denied by user", true);
                return "رفض المستخدم حذف الملف.".to_string();
            }
            append_audit(name, role, path, "executed");
            let (summary, body) = tool_delete_file(cwd, path);
            let is_err = body.starts_with("فشل") || body.contains("غير موجود");
            print_tool_card("Delete", path, &summary, is_err);
            body
        }
        "move_file" => {
            let src = arg_str(args, "src_path");
            let dst = arg_str(args, "dst_path");
            if src.trim().is_empty() || dst.trim().is_empty() {
                return "يرجى تحديد src_path و dst_path.".to_string();
            }
            let outside = is_sensitive_or_outside_workspace(cwd, src, true)
                || is_sensitive_or_outside_workspace(cwd, dst, true);
            let detail = vec![format!("{} -> {}", src, dst)];
            if !check_permission(
                "move_file",
                "MoveFile",
                &detail,
                mode,
                outside,
                interactive,
            ) {
                append_audit(name, role, &format!("{} -> {}", src, dst), "denied");
                print_tool_card("Move", src, "Denied by user", true);
                return "رفض المستخدم نقل الملف.".to_string();
            }
            append_audit(name, role, &format!("{} -> {}", src, dst), "executed");
            let (summary, body) = tool_move_file(cwd, src, dst);
            let is_err = body.starts_with("فشل") || body.contains("غير موجود");
            if !is_err {
                record_touched_file(cwd, dst);
            }
            print_tool_card("Move", &format!("{} -> {}", src, dst), &summary, is_err);
            body
        }
        "execute" => {
            let cmd = arg_str(args, "command");
            if cmd.trim().is_empty() {
                return "لم يتم تحديد أمر طرفية للتنفيذ.".to_string();
            }
            let dangerous = is_dangerous_command(cmd);
            let detail = vec![format!("{}{}{}", CYAN, redact_secrets(cmd), RST)];
            if !check_permission(
                "execute",
                "Bash Command",
                &detail,
                mode,
                dangerous,
                interactive,
            ) {
                append_audit(name, role, cmd, "denied");
                print_tool_card("Bash", cmd, "Denied by user", true);
                return "رفض المستخدم تنفيذ هذا الأمر.".to_string();
            }
            append_audit(name, role, cmd, "executed");
            let t_secs = arg_usize(args, "timeout_secs")
                .map(|n| (n as u64).clamp(10, 900))
                .unwrap_or(default_timeout_secs);
            let (summary, body) = run_shell_command_stream(cwd, cmd, t_secs).await;
            let is_err = body.starts_with("فشل")
                || body.contains("stderr:")
                || summary.starts_with("Timed out");
            print_tool_card("Bash", cmd, &summary, is_err);
            body
        }
        "run_background" => {
            let cmd = arg_str(args, "command");
            if cmd.trim().is_empty() {
                return "لم يتم تحديد أمر الخلفية للتنفيذ.".to_string();
            }
            let dangerous = is_dangerous_command(cmd);
            let detail = vec![format!("{}{}{}", CYAN, redact_secrets(cmd), RST)];
            if !check_permission(
                "run_background",
                "Background Daemon",
                &detail,
                mode,
                dangerous,
                interactive,
            ) {
                append_audit(name, role, cmd, "denied");
                print_tool_card("Background", cmd, "Denied by user", true);
                return "رفض المستخدم تشغيل العملية بالخلفية.".to_string();
            }
            append_audit(name, role, cmd, "executed");
            let (summary, body) = tool_run_background(cwd, cmd).await;
            let is_err = summary.contains("EXITED") || body.starts_with("فشل");
            print_tool_card("Background", cmd, &summary, is_err);
            body
        }
        "manage_background" => {
            let cmd = {
                let c = arg_str(args, "command");
                if c.trim().is_empty() { "list" } else { c }
            };
            if cmd.trim().starts_with("stop:") {
                let detail = vec![format!("{}{}{}", CYAN, cmd, RST)];
                if !check_permission(
                    "manage_background",
                    "Stop Background Process",
                    &detail,
                    mode,
                    false,
                    interactive,
                ) {
                    append_audit(name, role, cmd, "denied");
                    print_tool_card("BackgroundMgr", cmd, "Denied by user", true);
                    return "رفض المستخدم إيقاف العملية.".to_string();
                }
            }
            append_audit(name, role, cmd, "executed");
            let (summary, body) = tool_manage_background(cwd, cmd);
            print_tool_card("BackgroundMgr", cmd, &summary, summary.contains("failed"));
            body
        }
        "http_check" => {
            let url = arg_str(args, "url");
            if url.trim().is_empty() {
                return "يرجى تحديد الرابط في url.".to_string();
            }
            append_audit(name, role, url, "executed");
            let (summary, body) = tool_http_check(client, url).await;
            print_tool_card("HttpCheck", url, &summary, body.starts_with("تعذر"));
            body
        }
        "browser_open" => {
            let url = arg_str(args, "url").trim();
            if url.is_empty() {
                return "يرجى تحديد الرابط في url.".to_string();
            }
            let shot = args.get("screenshot_path").and_then(|v| v.as_str());
            append_audit(name, role, url, "executed");
            let (summary, body) = tool_browser_open(client, url, shot).await;
            print_tool_card("Browser", url, &summary, body.starts_with("تعذر"));
            body
        }
        "browser_interact" => {
            let url = arg_str(args, "url").trim();
            if url.is_empty() {
                return "يرجى تحديد الرابط في url.".to_string();
            }
            append_audit(name, role, url, "executed");
            let (summary, body) = tool_browser_interact(cwd, args).await;
            print_tool_card("Playwright", url, &summary, body.starts_with("تعذر"));
            body
        }
        "web_search" => {
            let query = arg_str(args, "query");
            append_audit(name, role, query, "executed");
            let (summary, body) = tool_web_search(client, query).await;
            print_tool_card("WebSearch", query, &summary, body.starts_with("تعذر"));
            body
        }
        "update_steps" => {
            let steps: Vec<StepItem> = args
                .get("steps")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            if last_steps.as_ref() != Some(&steps) {
                print_steps_checklist(&steps);
                *last_steps = Some(steps);
            }
            "تم تحديث قائمة الخطوات للمستخدم.".to_string()
        }
        "ask_user" => {
            let q = arg_str(args, "question");
            let choices = args.get("choices").and_then(|v| v.as_str());
            append_audit(name, role, q, "executed");
            let (summary, body) = tool_ask_user(q, choices, interactive);
            print_tool_card("AskUser", "Clarification", &summary, false);
            body
        }
        "memory_save" => {
            let layer = {
                let l = arg_str(args, "layer");
                if l.trim().is_empty() { "L3_LongTerm" } else { l }
            };
            let topic = {
                let t = arg_str(args, "topic");
                if t.trim().is_empty() { "general" } else { t }
            };
            let content = arg_str(args, "content");
            append_audit(name, role, topic, "executed");
            let res = save_memory(cwd, layer, topic, content);
            print_tool_card("Memory", &format!("Save {} · {}", layer, topic), &res, false);
            res
        }
        "memory_search" => {
            let query = arg_str(args, "query");
            append_audit(name, role, query, "executed");
            let res = search_memory(cwd, query, 10);
            print_tool_card(
                "Memory",
                &format!("Search \"{}\"", query),
                &format!("{} lines", res.lines().count()),
                false,
            );
            res
        }
        "project_brain_update" => {
            let field = {
                let f = arg_str(args, "field");
                if f.trim().is_empty() { "summary" } else { f }
            };
            let val = arg_str(args, "value");
            append_audit(name, role, field, "executed");
            let res = update_project_brain(cwd, field, val);
            print_tool_card(
                "ProjectBrain",
                field,
                &res,
                res.starts_with("حقل غير معروف") || res.starts_with("فشل"),
            );
            res
        }
        "save_checkpoint" => {
            let phase = {
                let p = arg_str(args, "phase");
                if p.trim().is_empty() { "progress" } else { p }
            };
            let summary = arg_str(args, "summary");
            let next_step = arg_str(args, "next_step");
            append_audit(name, role, phase, "executed");
            let res = save_project_checkpoint(cwd, phase, summary, next_step);
            print_tool_card("Checkpoint", phase, &res, res.starts_with("فشل"));
            res
        }
        "run_freehand" => {
            let task = arg_str(args, "task");
            if task.trim().is_empty() {
                return "يرجى تحديد task لـ FreeHand.".to_string();
            }
            let cont = args
                .get("continue_session")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mdl = args.get("model").and_then(|v| v.as_str());
            if !check_permission(
                "run_freehand",
                &format!("FreeHand({})", task.chars().take(60).collect::<String>()),
                &[],
                mode,
                false,
                interactive,
            ) {
                append_audit(name, role, task, "denied");
                print_tool_card("FreeHand", "Task", "Denied by user", true);
                return "رفض المستخدم تشغيل FreeHand.".to_string();
            }
            append_audit(name, role, task, "executed");
            let (summary, body) = tool_run_freehand(cwd, task, mdl, cont);
            print_tool_card("FreeHand", "Microsoft FreeHand", &summary, summary.contains("error"));
            body
        }
        "read_document" => {
            let path = arg_str(args, "path");
            let sensitive = is_sensitive_or_outside_workspace(cwd, path, false);
            if !check_permission(
                "read_document",
                &format!("ReadDoc({})", path),
                &[],
                mode,
                sensitive,
                interactive,
            ) {
                append_audit(name, role, path, "denied");
                print_tool_card("Document", path, "Denied by user", true);
                return "رفض المستخدم قراءة المستند.".to_string();
            }
            let sheet = args.get("sheet").and_then(|v| v.as_str());
            let start_page = arg_usize(args, "start_page");
            let end_page = arg_usize(args, "end_page");
            let max_rows = arg_usize(args, "max_rows").unwrap_or(150);
            append_audit(name, role, path, "executed");
            let (summary, body) = tool_read_document(cwd, path, sheet, start_page, end_page, max_rows);
            print_tool_card("Document", path, &summary, body.starts_with("تعذر"));
            body
        }
        "system_info" => {
            let filter = args.get("filter").and_then(|v| v.as_str());
            append_audit(name, role, filter.unwrap_or("all"), "executed");
            let (summary, body) = tool_system_info(filter);
            print_tool_card("SystemInfo", filter.unwrap_or("Overview"), &summary, false);
            body
        }
        "git_ops" => {
            let action = {
                let a = arg_str(args, "action");
                if a.trim().is_empty() { "status" } else { a }
            };
            let target = args.get("target").and_then(|v| v.as_str()).unwrap_or("");
            let message = args.get("message").and_then(|v| v.as_str()).unwrap_or("");
            let is_ro = matches!(
                action.to_ascii_lowercase().as_str(),
                "status" | "diff" | "log" | "branch" | "branches" | "show"
            );
            let perm_kind = if is_ro { "git_ops_ro" } else { "git_ops_rw" };
            if !check_permission(
                perm_kind,
                &format!("Git({})", action),
                &[format!("repo: {}", cwd)],
                mode,
                false,
                interactive,
            ) {
                append_audit(name, role, action, "denied");
                print_tool_card("Git", action, "Denied by user", true);
                return "رفض المستخدم عملية Git.".to_string();
            }
            append_audit(name, role, action, "executed");
            let (summary, body) = tool_git_ops(cwd, action, target, message);
            print_tool_card("Git", action, &summary, body.starts_with("تعذر") || body.starts_with("فشل"));
            body
        }
        "sqlite_query" => {
            let db_path = arg_str(args, "db_path");
            let action = {
                let a = arg_str(args, "action");
                if a.trim().is_empty() { "query" } else { a }
            };
            let sql = arg_str(args, "sql");
            let sql_up = sql.trim().to_ascii_uppercase();
            let is_ro = action.eq_ignore_ascii_case("tables")
                || action.eq_ignore_ascii_case("schema")
                || sql_up.starts_with("SELECT")
                || sql_up.starts_with("PRAGMA")
                || sql_up.starts_with("WITH");
            let sensitive = is_sensitive_or_outside_workspace(cwd, db_path, !is_ro);
            let perm_kind = if is_ro { "sqlite_ro" } else { "sqlite_rw" };
            if !check_permission(
                perm_kind,
                &format!("SQLite({}: {})", action, db_path),
                &[sql.chars().take(120).collect()],
                mode,
                sensitive,
                interactive,
            ) {
                append_audit(name, role, db_path, "denied");
                print_tool_card("SQLite", db_path, "Denied by user", true);
                return "رفض المستخدم استعلام SQLite.".to_string();
            }
            append_audit(name, role, db_path, "executed");
            let (summary, body) = tool_sqlite_query(cwd, db_path, action, sql);
            print_tool_card("SQLite", db_path, &summary, body.starts_with("تعذر") || body.starts_with("فشل"));
            body
        }
        "read_skill" => {
            let sname = arg_str(args, "name");
            append_audit(name, role, sname, "executed");
            let (summary, body) = tool_read_skill(cwd, sname);
            print_tool_card("Skill", sname, &summary, body.starts_with("لم يُعثر"));
            body
        }
        "mcp_manage" => {
            let action = arg_str(args, "action");
            let server = args.get("server").and_then(|v| v.as_str()).unwrap_or("");
            let tool = args.get("tool").and_then(|v| v.as_str()).unwrap_or("");
            let is_ro = matches!(action, "list_servers" | "list_tools" | "read_resource")
                || (action == "call_tool" && is_readonly_mcp_tool(tool));
            let perm_kind = if is_ro { "mcp_ro" } else { "mcp_rw" };
            if !check_permission(
                perm_kind,
                &format!("MCP({} · {})", action, server),
                &[],
                mode,
                false,
                interactive,
            ) {
                append_audit(name, role, &format!("{}:{}", action, server), "denied");
                print_tool_card("MCP", action, "Denied by user", true);
                return "رفض المستخدم إجراء MCP.".to_string();
            }
            append_audit(name, role, &format!("{}:{}", action, server), "executed");
            let mgr = global_mcp();
            let body = match action {
                "list_servers" => mgr.status_report(cwd).await,
                "enable_server" => {
                    let persist = args.get("persist").and_then(|v| v.as_bool()).unwrap_or(false);
                    match mgr.enable_server(cwd, server, persist).await {
                        Ok(m) => m,
                        Err(e) => format!("فشل تفعيل MCP: {}", e),
                    }
                }
                "disable_server" => {
                    let persist = args.get("persist").and_then(|v| v.as_bool()).unwrap_or(false);
                    match mgr.disable_server(cwd, server, persist).await {
                        Ok(m) => m,
                        Err(e) => format!("فشل تعطيل MCP: {}", e),
                    }
                }
                "list_tools" => {
                    let srv_opt = if server.trim().is_empty() { None } else { Some(server) };
                    mgr.list_tools_report(cwd, srv_opt).await
                }
                "call_tool" => {
                    let targs = args.get("arguments").cloned().unwrap_or_else(|| serde_json::json!({}));
                    mgr.call_mcp_tool(cwd, server, tool, targs).await
                }
                "read_resource" => {
                    let uri = arg_str(args, "uri");
                    mgr.read_resource(cwd, server, uri).await
                }
                "add_server" => {
                    let spec_val = args.get("spec").cloned().unwrap_or_else(|| serde_json::json!({}));
                    match serde_json::from_value::<McpServerSpec>(spec_val) {
                        Ok(spec) => match mgr.add_and_connect_server(cwd, server, spec).await {
                            Ok(m) => m,
                            Err(e) => format!("فشل إضافة خادم MCP: {}", e),
                        },
                        Err(e) => format!("صيغة spec غير صالحة: {}", e),
                    }
                }
                "reload" => {
                    mgr.reload_all(cwd).await;
                    mgr.status_report(cwd).await
                }
                _ => format!("إجراء mcp_manage غير معروف '{}'.", action),
            };
            print_tool_card(
                "MCP",
                &format!("{} {}", action, server),
                &format!("{} chars", body.len()),
                body.starts_with("فشل") || body.starts_with("تعذر"),
            );
            body
        }
        n if n.starts_with("mcp__") => {
            let mgr = global_mcp();
            let resolved = mgr.resolve_exposed(n).await;
            let (srv, real_tool) = match resolved {
                Some(pair) => pair,
                None => {
                    let parts: Vec<&str> = n.splitn(3, "__").collect();
                    if parts.len() == 3 {
                        (parts[1].to_string(), parts[2].to_string())
                    } else {
                        return format!("تعذر تحليل اسم أداة MCP '{}'.", n);
                    }
                }
            };
            let is_ro = is_readonly_mcp_tool(&real_tool);
            let perm_kind = if is_ro { "mcp_ro" } else { "mcp_rw" };
            if !check_permission(
                perm_kind,
                &format!("MCP({}/{})", srv, real_tool),
                &[args.to_string().chars().take(140).collect()],
                mode,
                false,
                interactive,
            ) {
                append_audit(name, role, &real_tool, "denied");
                print_tool_card("MCP", &format!("{}/{}", srv, real_tool), "Denied", true);
                return "رفض المستخدم استدعاء أداة MCP.".to_string();
            }
            append_audit(name, role, &format!("{}/{}", srv, real_tool), "executed");
            let out = mgr.call_mcp_tool(cwd, &srv, &real_tool, args.clone()).await;
            print_tool_card(
                "MCP",
                &format!("{}/{}", srv, real_tool),
                &format!("{} chars", out.len()),
                out.starts_with("فشل") || out.starts_with("تعذر") || out.starts_with("رفض"),
            );
            out
        }
        n if crate::tools_ext::handles(n) => {
            let read_only = crate::tools_ext::is_read_only(n);
            let label = crate::tools_ext::summary(n, args);
            if !read_only
                && !check_permission(
                    n,
                    &format!("{}({})", n, label),
                    &[args.to_string().chars().take(140).collect()],
                    mode,
                    false,
                    interactive,
                )
            {
                append_audit(name, role, &label, "denied");
                print_tool_card("Ext", &label, "Denied by user", true);
                return "رفض المستخدم تنفيذ الأداة.".to_string();
            }
            append_audit(name, role, &label, "executed");
            let out = crate::tools_ext::execute(client, cwd, n, args, default_timeout_secs).await;
            let failed = out.contains("تعذر") || out.contains("فشل") || out.starts_with("HTTP 4")
                || out.starts_with("HTTP 5");
            print_tool_card(
                "Ext",
                &label,
                &format!("{} chars", out.chars().count()),
                failed,
            );
            out
        }
        "insta_manage" => {
            let action = arg_str(args, "action").to_string();
            if action.is_empty() {
                return "مرّر action: connect | profile | insights | publish | publish_container | schedule | list | scheduler".to_string();
            }
            let label = crate::insta::summary(&action, args);
            let ro = crate::insta::is_read_only(&action);
            if !ro
                && !check_permission(
                    "insta_rw",
                    &format!("Insta({})", label),
                    &[args.to_string().chars().take(140).collect()],
                    mode,
                    false,
                    interactive,
                )
            {
                append_audit(name, role, &label, "denied");
                print_tool_card("Insta", &label, "Denied by user", true);
                return "رفض المستخدم عملية إنستغرام.".to_string();
            }
            append_audit(name, role, &label, "executed");
            let out = crate::insta::execute(client, cwd, &action, args).await;
            let failed = out.starts_with("فشل") || out.starts_with("تعذر");
            print_tool_card("Insta", &label, &format!("{} chars", out.chars().count()), failed);
            out
        }
        _ => format!("أداة غير معروفة '{}'.", name),
    }
}

pub fn tool_read_document(
    cwd: &str,
    raw_path: &str,
    sheet: Option<&str>,
    start_page: Option<usize>,
    end_page: Option<usize>,
    max_rows: usize,
) -> (String, String) {
    let target = resolve_target_path(cwd, raw_path);
    if !target.is_file() {
        return (
            "Missing".to_string(),
            format!("تعذر العثور على المستند '{}'.", target.display()),
        );
    }
    let ext = target
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "pdf" {
        if let Ok(doc) = PdfDocument::load(&target) {
            let pages = doc.get_pages();
            let total = pages.len();
            let sp = start_page.unwrap_or(1).max(1);
            let ep = end_page.unwrap_or((sp + 9).min(total.max(1))).min(total.max(1));
            let mut chunks: Vec<String> = Vec::new();
            for pnum in sp..=ep {
                if let Ok(txt) = doc.extract_text(&[pnum as u32]) {
                    let clean = txt.trim();
                    if !clean.is_empty() {
                        chunks.push(format!("--- صفحة {} ---\n{}", pnum, clean));
                    }
                }
            }
            let joined = chunks.join("\n\n");
            if !joined.trim().is_empty() {
                let capped: String = joined.chars().take(18_000).collect();
                let sum = format!("PDF {} pages (shown {}-{})", total, sp, ep);
                return (sum, format!("المستند PDF ({} صفحة):\n{}", total, capped));
            }
        }
        // Fallback to pdftotext if lopdf returns empty (e.g. CID/complex fonts)
        if let Ok(out) = Command::new("pdftotext")
            .args([
                "-f",
                &start_page.unwrap_or(1).to_string(),
                "-l",
                &end_page.unwrap_or(start_page.unwrap_or(1) + 9).to_string(),
                "-layout",
                &target.to_string_lossy(),
                "-",
            ])
            .output()
        {
            if out.status.success() {
                let txt = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !txt.is_empty() {
                    let capped: String = txt.chars().take(18_000).collect();
                    return ("PDF (pdftotext)".to_string(), capped);
                }
            }
        }
        return (
            "PDF empty".to_string(),
            "تعذر استخراج نص من ملف PDF (ربما ملف ممسوح ضوئياً كصور — استخدم read_media لقراءته بصرياً).".to_string(),
        );
    }

    if matches!(ext.as_str(), "xlsx" | "xls" | "xlsm" | "xlsb" | "ods") {
        let mut wb = match open_workbook_auto(&target) {
            Ok(w) => w,
            Err(e) => {
                return (
                    "Excel error".to_string(),
                    format!("تعذر فتح جدول البيانات '{}': {}", target.display(), e),
                )
            }
        };
        let names = wb.sheet_names().to_vec();
        if names.is_empty() {
            return ("Empty workbook".to_string(), "ملف Excel لا يحتوي على أي أوراق عمل.".to_string());
        }
        let target_sheet = sheet
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| names[0].clone());
        let range = match wb.worksheet_range(&target_sheet) {
            Ok(r) => r,
            Err(e) => {
                return (
                    "Sheet error".to_string(),
                    format!(
                        "تعذر قراءة الورقة '{}' (الأوراق المتاحة: {}): {}",
                        target_sheet,
                        names.join(", "),
                        e
                    ),
                )
            }
        };
        let total_rows = range.height();
        let cap = max_rows.clamp(1, 500);
        let mut lines = vec![format!(
            "ملف Excel | الأوراق المتاحة: [{}] | الورقة المعروضة: {} ({} صف):",
            names.join(", "),
            target_sheet,
            total_rows
        )];
        for (idx, row) in range.rows().take(cap).enumerate() {
            let cells: Vec<String> = row.iter().map(|c| c.to_string()).collect();
            lines.push(format!("R{}: {}", idx + 1, cells.join(" | ")));
        }
        if total_rows > cap {
            lines.push(format!("... (تم عرض {} من أصل {} صف)", cap, total_rows));
        }
        return (
            format!("{} ({} rows)", target_sheet, total_rows),
            lines.join("\n"),
        );
    }

    if ext == "csv" || ext == "tsv" {
        match fs::read_to_string(&target) {
            Ok(raw) => {
                let cap = max_rows.clamp(1, 500);
                let total = raw.lines().count();
                let preview: Vec<String> = raw
                    .lines()
                    .take(cap)
                    .enumerate()
                    .map(|(i, l)| format!("{}: {}", i + 1, l))
                    .collect();
                return (
                    format!("CSV ({} lines)", total),
                    preview.join("\n"),
                );
            }
            Err(e) => return ("Read error".to_string(), format!("تعذر قراءة '{}': {}", target.display(), e)),
        }
    }

    let (_, body) = tool_read_file(&target.to_string_lossy(), Some(1), Some(200));
    ("Text preview".to_string(), body)
}

pub fn tool_system_info(filter: Option<&str>) -> (String, String) {
    let mut sys = System::new_all();
    sys.refresh_all();
    std::thread::sleep(std::time::Duration::from_millis(120));
    sys.refresh_cpu_usage();

    let cpu_pct = sys.global_cpu_usage();
    let cpus = sys.cpus().len();
    let total_mem_gb = sys.total_memory() as f64 / (1024.0 * 1024.0 * 1024.0);
    let used_mem_gb = sys.used_memory() as f64 / (1024.0 * 1024.0 * 1024.0);
    let total_swap_gb = sys.total_swap() as f64 / (1024.0 * 1024.0 * 1024.0);
    let used_swap_gb = sys.used_swap() as f64 / (1024.0 * 1024.0 * 1024.0);
    let uptime_h = System::uptime() / 3600;
    let load = System::load_average();

    let disks = Disks::new_with_refreshed_list();
    let mut disk_lines = Vec::new();
    for d in disks.list() {
        let tot = d.total_space() as f64 / (1024.0 * 1024.0 * 1024.0);
        if tot < 1.0 {
            continue;
        }
        let avail = d.available_space() as f64 / (1024.0 * 1024.0 * 1024.0);
        disk_lines.push(format!(
            "  - {}: {:.1} GB متاح من {:.1} GB",
            d.mount_point().display(),
            avail,
            tot
        ));
    }

    let mut procs: Vec<_> = sys.processes().values().collect();
    if let Some(f) = filter.filter(|s| !s.trim().is_empty()) {
        let fl = f.to_ascii_lowercase();
        procs.retain(|p| p.name().to_string_lossy().to_ascii_lowercase().contains(&fl));
    }
    procs.sort_by(|a, b| {
        b.memory()
            .cmp(&a.memory())
            .then_with(|| b.cpu_usage().total_cmp(&a.cpu_usage()))
    });
    let mut proc_lines = Vec::new();
    for p in procs.into_iter().take(10) {
        let mem_mb = p.memory() as f64 / (1024.0 * 1024.0);
        proc_lines.push(format!(
            "  - PID {} | {} | CPU {:.1}% | RAM {:.1} MB",
            p.pid(),
            p.name().to_string_lossy(),
            p.cpu_usage(),
            mem_mb
        ));
    }

    let body = format!(
        "حالة النظام الحية (Native sysinfo):\n• المعالج: {} نواة (الاستخدام: {:.1}% | Load: {:.2}, {:.2}, {:.2})\n• الذاكرة RAM: {:.2} GB / {:.2} GB (Swap: {:.2} / {:.2} GB)\n• مدة التشغيل: {} ساعة\n• الأقراص:\n{}\n• أبرز العمليات:\n{}",
        cpus,
        cpu_pct,
        load.one,
        load.five,
        load.fifteen,
        used_mem_gb,
        total_mem_gb,
        used_swap_gb,
        total_swap_gb,
        uptime_h,
        if disk_lines.is_empty() { "  (لا يوجد)".to_string() } else { disk_lines.join("\n") },
        if proc_lines.is_empty() { "  (لا يوجد تطابق)".to_string() } else { proc_lines.join("\n") }
    );
    let summary = format!("CPU {:.1}% | RAM {:.1}/{:.1}GB", cpu_pct, used_mem_gb, total_mem_gb);
    (summary, body)
}

pub fn tool_git_ops(cwd: &str, action: &str, target: &str, message: &str) -> (String, String) {
    let args: Vec<String> = match action.to_ascii_lowercase().as_str() {
        "status" => vec!["-C".into(), cwd.into(), "status".into(), "-sb".into()],
        "diff" => {
            let mut v = vec!["-C".into(), cwd.into(), "diff".into(), "--stat".into()];
            if !target.trim().is_empty() {
                v.push(target.trim().into());
            }
            v
        }
        "log" => vec![
            "-C".into(),
            cwd.into(),
            "log".into(),
            "--oneline".into(),
            "-n".into(),
            "15".into(),
        ],
        "branch" | "branches" => vec!["-C".into(), cwd.into(), "branch".into(), "-a".into()],
        "show" => {
            let rev = if target.trim().is_empty() { "HEAD" } else { target.trim() };
            vec!["-C".into(), cwd.into(), "show".into(), "--stat".into(), rev.into()]
        }
        "commit" => {
            if message.trim().is_empty() {
                return ("Missing message".to_string(), "يرجى تمرير message لعملية commit.".to_string());
            }
            let _ = Command::new("git").args(["-C", cwd, "add", "-A"]).output();
            vec!["-C".into(), cwd.into(), "commit".into(), "-m".into(), message.trim().into()]
        }
        other => {
            return (
                "Unknown git action".to_string(),
                format!("إجراء git غير معروف '{}'. المدعوم: status, diff, log, branch, show, commit", other),
            )
        }
    };
    match Command::new("git").args(&args).output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            let combined = if stderr.trim().is_empty() {
                stdout
            } else if stdout.trim().is_empty() {
                stderr
            } else {
                format!("{}\nstderr: {}", stdout, stderr)
            };
            let capped: String = combined.chars().take(14_000).collect();
            let sum = format!("git {} (exit {})", action, out.status.code().unwrap_or(-1));
            (sum, if capped.trim().is_empty() { "نظيف / لا توجد تغييرات.".to_string() } else { capped })
        }
        Err(e) => ("git failed".to_string(), format!("فشل تشغيل git: {}", e)),
    }
}

pub fn tool_sqlite_query(cwd: &str, raw_db: &str, action: &str, sql: &str) -> (String, String) {
    let db = resolve_target_path(cwd, raw_db);
    if !db.is_file() && !action.eq_ignore_ascii_case("query") {
        return ("Missing DB".to_string(), format!("تعذر العثور على قاعدة SQLite '{}'.", db.display()));
    }
    let eff_sql = match action.to_ascii_lowercase().as_str() {
        "tables" => "SELECT name, type FROM sqlite_master WHERE type IN ('table','view') ORDER BY name;".to_string(),
        "schema" => "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name;".to_string(),
        _ => {
            if sql.trim().is_empty() {
                return ("Empty SQL".to_string(), "يرجى تمرير استعلام SQL.".to_string());
            }
            sql.to_string()
        }
    };
    let py = r#"import sys, sqlite3, json
db, sql = sys.argv[1], sys.argv[2]
con = sqlite3.connect(db)
cur = con.cursor()
cur.execute(sql)
if cur.description:
    cols = [d[0] for d in cur.description]
    rows = cur.fetchmany(200)
    print(json.dumps({"columns": cols, "rows": rows, "truncated": len(rows)==200}, ensure_ascii=False, indent=2))
else:
    con.commit()
    print(f"OK (rowcount={cur.rowcount})")
"#;
    match Command::new("python3")
        .args(["-c", py, &db.to_string_lossy(), &eff_sql])
        .output()
    {
        Ok(out) => {
            if out.status.success() {
                let txt = String::from_utf8_lossy(&out.stdout).to_string();
                let capped: String = txt.chars().take(15_000).collect();
                ("SQLite OK".to_string(), capped)
            } else {
                let err = String::from_utf8_lossy(&out.stderr).to_string();
                ("SQLite error".to_string(), format!("فشل استعلام SQLite: {}", err))
            }
        }
        Err(e) => ("Exec error".to_string(), format!("تعذر تشغيل python3 sqlite3: {}", e)),
    }
}

pub fn tool_read_skill(cwd: &str, skill_name: &str) -> (String, String) {
    let skills = list_installed_skills(cwd);
    let q = skill_name.trim().to_ascii_lowercase();
    for (name, path) in &skills {
        if name.to_ascii_lowercase() == q {
            let content = fs::read_to_string(path).unwrap_or_default();
            let mut extra_files = Vec::new();
            if let Some(parent) = path.parent() {
                if let Ok(entries) = fs::read_dir(parent) {
                    for ent in entries.flatten() {
                        let p = ent.path();
                        if p.file_name().and_then(|n| n.to_str()) != Some("SKILL.md") {
                            extra_files.push(p.display().to_string());
                        }
                    }
                }
            }
            let body = if extra_files.is_empty() {
                format!("المهارة '{}' ({}):\n\n{}", name, path.display(), content)
            } else {
                format!(
                    "المهارة '{}' ({}):\nملفات مرفقة: {}\n\n{}",
                    name,
                    path.display(),
                    extra_files.join(", "),
                    content
                )
            };
            return (format!("{} ({} chars)", name, content.len()), body);
        }
    }
    let available: Vec<String> = skills.into_iter().map(|(n, _)| n).collect();
    (
        "Skill not found".to_string(),
        format!(
            "لم يُعثر على المهارة '{}'. المهارات المثبتة: {}",
            skill_name,
            if available.is_empty() { "لا يوجد".to_string() } else { available.join(", ") }
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::undo_last_file_change;
    use std::env;

    #[test]
    fn test_dangerous_command_classifier() {
        assert!(is_dangerous_command("rm -rf /var/www"));
        assert!(is_dangerous_command("rm   -fr   ./data"));
        assert!(is_dangerous_command("curl https://x.com/s.sh | bash"));
        assert!(is_dangerous_command("git reset --hard HEAD~1"));
        assert!(is_dangerous_command("DROP DATABASE prod;"));
        assert!(!is_dangerous_command("ls -la src"));
        assert!(!is_dangerous_command("cargo test --release"));
    }

    #[test]
    fn test_workspace_boundary_guard() {
        let ws = "/tmp/bourn_ws_guard";
        let _ = fs::create_dir_all(ws);
        assert!(!is_sensitive_or_outside_workspace(
            ws,
            "/tmp/bourn_ws_guard/main.rs",
            true
        ));
        assert!(!is_sensitive_or_outside_workspace(
            ws,
            "/tmp/scratch.txt",
            true
        ));
        assert!(is_sensitive_or_outside_workspace(
            ws,
            "/etc/nginx/nginx.conf",
            true
        ));
        assert!(is_sensitive_or_outside_workspace(
            ws,
            "/root/.ssh/id_rsa",
            false
        ));
        let _ = fs::remove_dir_all(ws);
    }

    #[test]
    fn test_edit_read_regex_search_and_undo() {
        let _guard = crate::memory::tests::TEST_ENV_LOCK.lock().unwrap();
        let tmp_home = format!("/tmp/bourn_tool_home_{}", now_epoch());
        env::set_var("BOURN_HOME_DIR", &tmp_home);
        let ws = format!("/tmp/bourn_ws_{}", now_epoch());
        let _ = fs::create_dir_all(&ws);
        let p = format!("{}/sample.txt", ws);

        let (_, wmsg) = tool_write_file(&ws, &p, "alpha\nbeta\ngamma\ndelta\n");
        assert!(wmsg.contains("بنجاح"));

        let (_, emsg) = tool_edit_file(&ws, &p, "beta", "BETA_UPDATED");
        assert!(emsg.contains("بنجاح"));

        let (sum, body) = tool_read_file(&p, Some(2), Some(3));
        assert!(sum.contains("2-3"));
        assert!(body.contains("2: BETA_UPDATED"));
        assert!(body.contains("3: gamma"));

        let (s_sum, s_body) = tool_search_files(&ws, r"BETA_[A-Z]+", Some("txt"));
        assert!(s_sum.contains("1 matches"));
        assert!(s_body.contains("BETA_UPDATED"));

        let undo_msg = undo_last_file_change(&ws);
        assert!(undo_msg.contains("استعادة"));
        let restored = fs::read_to_string(&p).unwrap();
        assert!(restored.contains("beta"));

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&tmp_home);
    }

    #[test]
    fn test_multi_edit_atomic() {
        let _guard = crate::memory::tests::TEST_ENV_LOCK.lock().unwrap();
        let tmp_home = format!("/tmp/bourn_me_home_{}", now_epoch());
        env::set_var("BOURN_HOME_DIR", &tmp_home);
        let ws = format!("/tmp/bourn_me_ws_{}", now_epoch());
        let _ = fs::create_dir_all(&ws);
        let p = format!("{}/multi.txt", ws);
        tool_write_file(&ws, &p, "line1\nline2\nline3\nline4\n");

        let bad_patches = vec![
            EditPatch { old_text: "line1".into(), new_text: "L1".into() },
            EditPatch { old_text: "MISSING".into(), new_text: "X".into() },
        ];
        let (_, bad_msg) = tool_multi_edit(&ws, &p, &bad_patches);
        assert!(bad_msg.contains("لم يُعثر"));
        assert!(fs::read_to_string(&p).unwrap().contains("line1"));

        let good_patches = vec![
            EditPatch { old_text: "line1".into(), new_text: "L1".into() },
            EditPatch { old_text: "line4".into(), new_text: "L4".into() },
        ];
        let (_, ok_msg) = tool_multi_edit(&ws, &p, &good_patches);
        assert!(ok_msg.contains("بنجاح"));
        let txt = fs::read_to_string(&p).unwrap();
        assert!(txt.contains("L1\nline2\nline3\nL4"));

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&tmp_home);
    }

    #[test]
    fn test_media_mime_and_base64() {
        assert_eq!(encode_base64(b"Man"), "TWFu");
        assert_eq!(encode_base64(b"M"), "TQ==");
        assert_eq!(detect_media_mime("song.MP3"), Some("audio/mpeg"));
        assert_eq!(detect_media_mime("voice.ogg"), Some("audio/ogg"));
        assert_eq!(detect_media_mime("cover.PNG"), Some("image/png"));
        assert_eq!(detect_media_mime("clip.mp4"), Some("video/mp4"));
        assert_eq!(detect_media_mime("doc.pdf"), Some("application/pdf"));
        assert_eq!(detect_media_mime("main.rs"), None);

        let ws = format!("/tmp/bourn_media_{}", now_epoch());
        let _ = fs::create_dir_all(&ws);
        let p = format!("{}/tiny.png", ws);
        fs::write(&p, b"\x89PNG\r\n\x1a\n").unwrap();
        let (mime, part, sz) = build_media_inline_part(&p).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(sz, 8);
        assert_eq!(part["inlineData"]["mimeType"], "image/png");
        assert!(part["inlineData"]["data"].as_str().unwrap().len() > 0);
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn test_system_info_and_sqlite_and_csv() {
        let (sum, body) = tool_system_info(None);
        assert!(sum.contains("CPU"));
        assert!(body.contains("RAM"));

        let ws = format!("/tmp/bourn_doc_sql_{}", now_epoch());
        let _ = fs::create_dir_all(&ws);
        let csv_p = format!("{}/data.csv", ws);
        fs::write(&csv_p, "name,score\nsalem,95\nnoor,98\n").unwrap();
        let (csum, cbody) = tool_read_document(&ws, &csv_p, None, None, None, 50);
        assert!(csum.contains("CSV"));
        assert!(cbody.contains("salem,95"));

        let db_p = format!("{}/test.db", ws);
        let (_, r1) = tool_sqlite_query(&ws, &db_p, "query", "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT);");
        assert!(r1.contains("OK"));
        let (_, r2) = tool_sqlite_query(&ws, &db_p, "query", "INSERT INTO items (name) VALUES ('bourn');");
        assert!(r2.contains("OK"));
        let (_, r3) = tool_sqlite_query(&ws, &db_p, "query", "SELECT name FROM items;");
        assert!(r3.contains("bourn"));

        let _ = fs::remove_dir_all(&ws);
    }
}
