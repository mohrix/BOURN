//! أدوات إضافية (v1.1.0)
//! ------------------------------------------------------------------
//! read_many   : قراءة عدة ملفات/نطاقات في استدعاء واحد
//! search_code : بحث Regex مع سياق وأرقام أسطر وفلتر glob
//! outline     : استخراج هيكل الرموز (دوال/أنواع) بأرقام الأسطر
//! apply_patch : تطبيق unified diff ذرّي + نسخة احتياطية
//! fetch_url   : HTTP كامل + تنظيف HTML + offset/limit + حفظ الرد
//! json_query  : استعلام بمسار داخل JSON (data.items[0].name / [*])
//! diff_files  : فرق موحّد بين ملفين أو ملف وrev داخل Git
//!
//! كل الدوال هنا مستقلة عن بقية الأدوات: لا تعتمد إلا على مساعدات
//! الذاكرة (نسخة احتياطية/كتابة ذرّية) وعلى المكتبات الموجودة أصلًا.

use crate::memory::{create_file_backup, record_touched_file, write_atomic};
use regex::{Regex, RegexBuilder};
use reqwest::{Client, Method};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const EXT_TOOLS: [&str; 7] = [
    "read_many",
    "search_code",
    "outline",
    "apply_patch",
    "fetch_url",
    "json_query",
    "diff_files",
];

const DEFAULT_MAX_CHARS: usize = 200_000;
const HARD_MAX_CHARS: usize = 400_000;

pub fn handles(name: &str) -> bool {
    EXT_TOOLS.contains(&name)
}

pub fn is_read_only(name: &str) -> bool {
    matches!(
        name,
        "read_many" | "search_code" | "outline" | "fetch_url" | "json_query" | "diff_files"
    )
}

pub fn summary(name: &str, args: &Value) -> String {
    let g = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("");
    match name {
        "read_many" => {
            let paths = args
                .get("paths")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            let items = args
                .get("items")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            format!("{} ملف", paths + items)
        }
        "search_code" => format!("\"{}\" في {}", g("pattern"), blank(g("path"), ".")),
        "outline" => g("path").to_string(),
        "apply_patch" => g("path").to_string(),
        "fetch_url" => format!("{} {}", blank(g("method"), "GET"), g("url")),
        "json_query" => format!("{} @ {}", blank(g("query"), "."), g("path")),
        "diff_files" => {
            let a = g("a");
            let b = g("b");
            if b.is_empty() {
                format!("{} ← {}", g("path"), blank(g("rev"), "HEAD~1"))
            } else {
                format!("{} ↔ {}", a, b)
            }
        }
        _ => name.to_string(),
    }
}

fn blank<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    if s.trim().is_empty() {
        fallback
    } else {
        s
    }
}

fn resolve(cwd: &str, p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        Path::new(cwd).join(path)
    }
}

fn clamp_chars(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        return s;
    }
    let cut: String = s.chars().take(max).collect();
    format!("{}\n\n… [اقتُطع الناتج عند {} حرف]", cut, max)
}

fn arg_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(|v| v.as_u64()).map(|n| n as usize)
}

fn arg_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

fn arg_str<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

// ==================================================================
// الموزّع
// ==================================================================

pub async fn execute(
    client: &Client,
    cwd: &str,
    name: &str,
    args: &Value,
    default_timeout_secs: u64,
) -> String {
    match name {
        "read_many" => tool_read_many(cwd, args),
        "search_code" => tool_search_code(cwd, args),
        "outline" => tool_outline(cwd, args),
        "apply_patch" => tool_apply_patch(cwd, args),
        "fetch_url" => tool_fetch_url(client, cwd, args, default_timeout_secs).await,
        "json_query" => tool_json_query(client, cwd, args).await,
        "diff_files" => tool_diff_files(cwd, args).await,
        other => format!("أداة إضافية غير معروفة '{}'.", other),
    }
}

// ==================================================================
// 1) read_many
// ==================================================================

struct ReadSpec {
    path: String,
    start: Option<usize>,
    end: Option<usize>,
}

/// يفهم الصيغ: `src/main.rs` / `src/main.rs:10-40` / `src/x.rs:120+30` / `src/x.rs#L10-L40`
fn parse_spec(raw: &str) -> ReadSpec {
    let trimmed = raw.trim();
    let (path_part, range_part) = if let Some(idx) = trimmed.rfind('#') {
        (&trimmed[..idx], Some(trimmed[idx + 1..].to_string()))
    } else {
        match trimmed.rfind(':') {
            Some(idx)
                if trimmed[idx + 1..]
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false) =>
            {
                (&trimmed[..idx], Some(trimmed[idx + 1..].to_string()))
            }
            _ => (trimmed, None),
        }
    };

    let (mut start, mut end) = (None, None);
    if let Some(r) = range_part {
        let r = r.trim().trim_start_matches('L');
        if let Some((a, b)) = r.split_once('-') {
            start = a.trim().parse::<usize>().ok();
            end = b.trim().trim_start_matches('L').parse::<usize>().ok();
        } else if let Some((a, n)) = r.split_once('+') {
            if let Ok(s) = a.trim().parse::<usize>() {
                start = Some(s);
                if let Ok(count) = n.trim().parse::<usize>() {
                    end = Some(s + count.saturating_sub(1));
                }
            }
        } else if let Ok(a) = r.parse::<usize>() {
            start = Some(a);
        }
    }

    ReadSpec {
        path: path_part.trim().to_string(),
        start,
        end,
    }
}

fn tool_read_many(cwd: &str, args: &Value) -> String {
    let mut specs: Vec<ReadSpec> = Vec::new();

    if let Some(arr) = args.get("items").and_then(|v| v.as_array()) {
        for it in arr {
            let p = it.get("path").and_then(|v| v.as_str()).unwrap_or("");
            if p.trim().is_empty() {
                continue;
            }
            specs.push(ReadSpec {
                path: p.to_string(),
                start: it.get("start_line").and_then(|v| v.as_u64()).map(|n| n as usize),
                end: it.get("end_line").and_then(|v| v.as_u64()).map(|n| n as usize),
            });
        }
    }
    if let Some(arr) = args.get("paths").and_then(|v| v.as_array()) {
        for it in arr {
            if let Some(s) = it.as_str() {
                if !s.trim().is_empty() {
                    specs.push(parse_spec(s));
                }
            }
        }
    }
    if specs.is_empty() {
        if let Some(s) = args.get("path").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                specs.push(parse_spec(s));
            }
        }
    }
    if specs.is_empty() {
        return "تعذر: مرّر 'paths' (مصفوفة) أو 'items' فيها path مع start_line/end_line.".to_string();
    }

    let max_chars = arg_usize(args, "max_chars")
        .unwrap_or(DEFAULT_MAX_CHARS)
        .min(HARD_MAX_CHARS);

    let mut out = String::new();
    let mut ok = 0usize;
    let mut failed = 0usize;

    for spec in specs {
        let full = resolve(cwd, &spec.path);
        if out.chars().count() > max_chars {
            out.push_str("\n… [توقف: تم بلوغ حد max_chars — اطلب بقية الملفات في استدعاء تالٍ]");
            break;
        }
        match fs::read_to_string(&full) {
            Ok(content) => {
                ok += 1;
                let lines: Vec<&str> = content.lines().collect();
                let total = lines.len();
                if total == 0 {
                    out.push_str(&format!(
                        "\n===== {} (ملف فارغ) =====\n",
                        spec.path
                    ));
                    continue;
                }
                let s = spec.start.unwrap_or(1).max(1);
                let e = spec.end.unwrap_or(s + 399).min(total).max(s);
                if s > total {
                    out.push_str(&format!(
                        "\n===== {} (تعذر: الملف {} سطر فقط) =====\n",
                        spec.path, total
                    ));
                    continue;
                }
                out.push_str(&format!(
                    "\n===== {} (الأسطر {}-{} من {}) =====\n",
                    spec.path, s, e, total
                ));
                for i in s..=e {
                    out.push_str(&format!("{:>5}| {}\n", i, lines[i - 1]));
                }
            }
            Err(err) => {
                failed += 1;
                out.push_str(&format!(
                    "\n===== {} (تعذر القراءة: {}) =====\n",
                    spec.path, err
                ));
            }
        }
    }

    let head = format!("تمت قراءة {} ملف (فشل {}).", ok, failed);
    clamp_chars(format!("{}\n{}", head, out), max_chars + 2000)
}

// ==================================================================
// 2) search_code
// ==================================================================

const SKIP_DIRS: [&str; 14] = [
    "target",
    "node_modules",
    ".git",
    "dist",
    "build",
    ".next",
    ".venv",
    "venv",
    "__pycache__",
    ".idea",
    ".gradle",
    ".cargo",
    "vendor",
    "Pods",
];

fn is_binary(path: &Path) -> bool {
    use std::io::Read;
    let mut buf = [0u8; 4096];
    match fs::File::open(path).and_then(|mut f| f.read(&mut buf)) {
        Ok(n) => {
            if n == 0 {
                return true;
            }
            buf[..n].iter().any(|b| *b == 0)
        }
        Err(_) => true,
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn glob_ok(filters: &[String], rel: &str, name: &str) -> bool {
    if filters.is_empty() {
        return true;
    }
    filters.iter().any(|f| {
        if f.contains('/') || f.contains("**") {
            wildcard_match(f.trim_start_matches("**/"), rel)
                || wildcard_match(f, rel)
                || wildcard_match(f, &format!("./{}", rel))
        } else {
            wildcard_match(f, name)
        }
    })
}

fn collect_files(root: &Path, out: &mut Vec<PathBuf>, depth: usize, max: usize) {
    if out.len() >= max || depth > 24 {
        return;
    }
    let rd = match fs::read_dir(root) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        if out.len() >= max {
            return;
        }
        if p.is_dir() {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if SKIP_DIRS.contains(&name) || name.starts_with('.') {
                continue;
            }
            collect_files(&p, out, depth + 1, max);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

fn tool_search_code(cwd: &str, args: &Value) -> String {
    let pattern = arg_str(args, "pattern").trim();
    if pattern.is_empty() {
        return "تعذر: 'pattern' مطلوب (تعبير نمطي Regex).".to_string();
    }
    let case_sensitive = arg_bool(args, "case_sensitive").unwrap_or(false);
    let context = arg_usize(args, "context").unwrap_or(0).min(10);
    let max_results = arg_usize(args, "max_results").unwrap_or(200).min(2000);
    let path_arg = blank(arg_str(args, "path"), ".");

    let mut filters: Vec<String> = Vec::new();
    if let Some(arr) = args.get("glob").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(s) = v.as_str() {
                if !s.trim().is_empty() {
                    filters.push(s.trim().to_string());
                }
            }
        }
    } else if let Some(s) = args.get("glob").and_then(|v| v.as_str()) {
        for part in s.split(',') {
            if !part.trim().is_empty() {
                filters.push(part.trim().to_string());
            }
        }
    }

    let re = match RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .build()
    {
        Ok(r) => r,
        Err(e) => return format!("تعذر: تعبير نمطي غير صالح ({})", e),
    };

    let root = resolve(cwd, path_arg);
    if !root.exists() {
        return format!("تعذر: المسار '{}' غير موجود.", path_arg);
    }

    let mut files: Vec<PathBuf> = Vec::new();
    if root.is_file() {
        files.push(root.clone());
    } else {
        collect_files(&root, &mut files, 0, 20_000);
    }

    let mut rows: Vec<String> = Vec::new();
    let mut hits = 0usize;
    let mut scanned = 0usize;
    let mut skipped = 0usize;

    'outer: for f in files {
        let rel = f
            .strip_prefix(&root)
            .ok()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| f.to_string_lossy().to_string());
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !glob_ok(&filters, &rel, name) {
            skipped += 1;
            continue;
        }
        if is_binary(&f) {
            skipped += 1;
            continue;
        }
        let content = match fs::read_to_string(&f) {
            Ok(c) => c,
            Err(_) => continue,
        };
        scanned += 1;
        let lines: Vec<&str> = content.lines().collect();
        let mut i = 0usize;
        while i < lines.len() {
            if re.is_match(lines[i]) {
                hits += 1;
                if context > 0 {
                    let s = i.saturating_sub(context);
                    let e = (i + context).min(lines.len().saturating_sub(1));
                    for k in s..=e {
                        let mark = if k == i { ">" } else { " " };
                        rows.push(format!("{}{}:{}: {}", mark, rel, k + 1, lines[k]));
                    }
                    rows.push("--".to_string());
                } else {
                    rows.push(format!("{}:{}: {}", rel, i + 1, lines[i]));
                }
                if hits >= max_results {
                    break 'outer;
                }
                i += 1;
                continue;
            }
            i += 1;
        }
    }

    if rows.is_empty() {
        return format!(
            "0 تطابق لـ '{}' (فُحص {} ملف، تُخطّي {}).",
            pattern, scanned, skipped
        );
    }
    let head = format!(
        "{} تطابق في {} ملف (فُحص {} ملف) لـ '{}'",
        hits, scanned, scanned, pattern
    );
    clamp_chars(format!("{}\n\n{}", head, rows.join("\n")), DEFAULT_MAX_CHARS)
}

// ==================================================================
// 3) outline
// ==================================================================

fn outline_patterns(ext: &str) -> Vec<(&'static str, &'static str)> {
    match ext {
        "rs" => vec![
            (r"^\s*(pub(\([^)]*\))?\s+)?(const\s+|unsafe\s+|async\s+|extern\s+)*fn\s+[A-Za-z_]", "دالة"),
            (r"^\s*(pub(\([^)]*\))?\s+)?(struct|enum|trait|union)\s+[A-Za-z_]", "نوع"),
            (r"^\s*(pub(\([^)]*\))?\s+)?impl\b", "impl"),
            (r"^\s*(pub(\([^)]*\))?\s+)?mod\s+[A-Za-z_]", "وحدة"),
            (r"^\s*(pub(\([^)]*\))?\s+)?(const|static|type)\s+[A-Za-z_]", "ثابت"),
            (r"^\s*macro_rules!\s+[A-Za-z_]", "ماكرو"),
        ],
        "py" => vec![
            (r"^\s*(async\s+)?def\s+[A-Za-z_]", "دالة"),
            (r"^\s*class\s+[A-Za-z_]", "صنف"),
        ],
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => vec![
            (r"^\s*(export\s+)?(default\s+)?(async\s+)?function\s+[\w$]", "دالة"),
            (r"^\s*(export\s+)?(default\s+)?(abstract\s+)?class\s+[\w$]", "صنف"),
            (r"^\s*(export\s+)?(interface|type|enum)\s+[\w$]", "نوع"),
            (r"^\s*(export\s+)?(const|let|var)\s+[\w$]+\s*=\s*(\(|async|function|\(?[\w$,\s]*\)?\s*=>)", "ثابت/دالة"),
            (r"^\s{2,}(public\s+|private\s+|protected\s+|static\s+|async\s+|get\s+|set\s+)*[\w$]+\s*\([^)]*\)\s*\{", "method"),
        ],
        "go" => vec![
            (r"^\s*func\s+(\([^)]*\)\s*)?[A-Za-z_]", "دالة"),
            (r"^\s*type\s+[A-Za-z_]", "نوع"),
            (r"^\s*(var|const)\s+[A-Za-z_]", "ثابت"),
        ],
        "java" | "kt" | "kts" | "cs" | "scala" => vec![
            (r"^\s*((public|private|protected|internal|static|final|abstract|sealed|data|open|override)\s+)*(class|interface|enum|object|record)\s+[A-Za-z_]", "نوع"),
            (r"^\s*((public|private|protected|internal|static|final|abstract|open|override|suspend)\s+)*fun\s+[A-Za-z_]", "دالة"),
            (r"^\s*((public|private|protected|static|final|abstract|synchronized|native)\s+)+[\w<>\[\],\s]+\s+[A-Za-z_]\w*\s*\([^;]*\)\s*(\{|throws)", "method"),
        ],
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" => vec![
            (r"^\s*(class|struct|enum|union|namespace)\s+[A-Za-z_]", "نوع"),
            (r"^\s*((static|inline|extern|virtual|const|unsigned|signed|struct|class)\s+)*[\w:<>\*&\[\]]+\s+\**&?\s*[A-Za-z_]\w*\s*\([^;]*\)\s*(\{|$)", "دالة"),
            (r"^\s*#\s*define\s+[A-Za-z_]", "ماكرو"),
        ],
        "php" => vec![
            (r"^\s*((public|private|protected|static|final|abstract)\s+)*function\s+[A-Za-z_]", "دالة"),
            (r"^\s*(abstract\s+|final\s+)?(class|interface|trait|enum)\s+[A-Za-z_]", "نوع"),
        ],
        "rb" => vec![
            (r"^\s*def\s+(self\.)?[A-Za-z_]", "دالة"),
            (r"^\s*(class|module)\s+[A-Z]", "نوع"),
        ],
        "swift" => vec![
            (r"^\s*((public|private|internal|fileprivate|open|static|final|override)\s+)*func\s+[A-Za-z_]", "دالة"),
            (r"^\s*((public|private|internal|open|final)\s+)*(class|struct|enum|protocol|extension)\s+[A-Za-z_]", "نوع"),
        ],
        "sh" | "bash" | "zsh" => vec![
            (r"^\s*(function\s+)?[A-Za-z_][\w-]*\s*\(\)\s*\{", "دالة"),
        ],
        _ => vec![
            (r"^\s*(pub\s+)?(def|func|fn|fun|class|struct|interface|trait|type|enum|object|module)\s+[A-Za-z_]", "رمز"),
        ],
    }
}

fn tool_outline(cwd: &str, args: &Value) -> String {
    let raw = arg_str(args, "path").trim();
    if raw.is_empty() {
        return "تعذر: 'path' مطلوب.".to_string();
    }
    let full = resolve(cwd, raw);
    let content = match fs::read_to_string(&full) {
        Ok(c) => c,
        Err(e) => return format!("تعذر قراءة '{}': {}", raw, e),
    };
    let ext = full
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let max_lines = arg_usize(args, "max_lines").unwrap_or(400).min(5000);
    let with_body = arg_bool(args, "with_signature").unwrap_or(true);

    let pats = outline_patterns(&ext);
    let compiled: Vec<(Regex, &'static str)> = pats
        .iter()
        .filter_map(|(p, kind)| Regex::new(p).ok().map(|r| (r, *kind)))
        .collect();

    let lines: Vec<&str> = content.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut depth: i32 = 0;
    let brace_lang = matches!(
        ext.as_str(),
        "rs" | "js" | "jsx" | "ts" | "tsx" | "go" | "java" | "kt" | "cs" | "c" | "h" | "cc"
            | "cpp" | "hpp" | "php" | "swift" | "scala" | "mjs" | "cjs"
    );

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let indent = if brace_lang {
            "  ".repeat(depth.max(0) as usize)
        } else {
            let lead = line.len() - line.trim_start().len();
            " ".repeat(lead / 2)
        };

        let mut matched_kind: Option<&'static str> = None;
        if !trimmed.is_empty() && !trimmed.starts_with("//") && !trimmed.starts_with('#')
            || (ext == "py" && trimmed.starts_with('#'))
        {
            for (re, kind) in &compiled {
                if re.is_match(line) {
                    matched_kind = Some(kind);
                    break;
                }
            }
        }

        if let Some(kind) = matched_kind {
            let body: String = if with_body {
                let t = trimmed.chars().take(140).collect::<String>();
                t
            } else {
                trimmed
                    .split('{')
                    .next()
                    .unwrap_or(trimmed)
                    .trim_end()
                    .chars()
                    .take(120)
                    .collect()
            };
            out.push(format!("{:>5} │ {}{:<8} {}", idx + 1, indent, format!("[{}]", kind), body));
            if out.len() >= max_lines {
                out.push("… [توقف عند max_lines — زوّد القيمة أو حدّد ملفًا أصغر]".to_string());
                break;
            }
        }

        if brace_lang {
            let opens = trimmed.matches('{').count() as i32;
            let closes = trimmed.matches('}').count() as i32;
            depth += opens - closes;
            if depth < 0 {
                depth = 0;
            }
        }
    }

    if out.is_empty() {
        return format!("لم أجد رموزًا واضحة في '{}' (امتداد: {}).", raw, blank(&ext, "?"));
    }
    let head = format!("هيكل '{}' ({} سطر، {} رمز):", raw, lines.len(), out.len());
    clamp_chars(format!("{}\n{}", head, out.join("\n")), DEFAULT_MAX_CHARS)
}

// ==================================================================
// 4) apply_patch
// ==================================================================

#[derive(Debug)]
struct Hunk {
    old_start: usize,
    old_len: usize,
    new_start: usize,
    new_len: usize,
    lines: Vec<(char, String)>,
}

fn parse_hunks(patch: &str) -> Result<Vec<Hunk>, String> {
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut current: Option<Hunk> = None;
    let re_header = Regex::new(r"^@@\s*-(\d+)(?:,(\d+))?\s*\+(\d+)(?:,(\d+))?\s*@@").unwrap();

    for raw in patch.lines() {
        if raw.starts_with("@@") {
            if let Some(h) = current.take() {
                hunks.push(h);
            }
            let caps = re_header
                .captures(raw)
                .ok_or_else(|| format!("ترويسة hunk غير مفهومة: {}", raw))?;
            let num = |i: usize| -> usize {
                caps.get(i)
                    .and_then(|m| m.as_str().parse::<usize>().ok())
                    .unwrap_or_else(|| if i == 2 || i == 4 { 1 } else { 0 })
            };
            current = Some(Hunk {
                old_start: num(1),
                old_len: num(2),
                new_start: num(3),
                new_len: num(4),
                lines: Vec::new(),
            });
            continue;
        }
        if current.is_none() {
            // تخطّي ترويسات --- / +++ وأي مقدمة
            continue;
        }
        if raw.starts_with("\\ No newline") {
            continue;
        }
        let h = current.as_mut().unwrap();
        let (tag, rest) = match raw.chars().next() {
            Some('+') => ('+', &raw[1..]),
            Some('-') => ('-', &raw[1..]),
            Some(' ') => (' ', &raw[1..]),
            None => (' ', ""),
            Some(_) => (' ', raw),
        };
        h.lines.push((tag, rest.to_string()));
    }
    if let Some(h) = current.take() {
        hunks.push(h);
    }
    if hunks.is_empty() {
        return Err("الباتش لا يحتوي على أي hunk (@@ ... @@).".to_string());
    }
    Ok(hunks)
}

fn block_of(h: &Hunk, want: char) -> Vec<String> {
    h.lines
        .iter()
        .filter(|(t, _)| *t == want || *t == ' ')
        .map(|(_, l)| l.clone())
        .collect()
}

fn find_block(orig: &[String], block: &[String], target: usize) -> Option<usize> {
    if block.is_empty() {
        return Some(target.min(orig.len()));
    }
    let eq = |a: &String, b: &String| a == b;
    let eq_trim = |a: &String, b: &String| a.trim_end() == b.trim_end();

    if target <= orig.len() && target + block.len() <= orig.len() {
        if (0..block.len()).all(|k| eq(&orig[target + k], &block[k])) {
            return Some(target);
        }
    } else if target + block.len() > orig.len() {
        // hunk خارج نهاية الملف
    }

    let lo = target.saturating_sub(200);
    let hi = (target + 200).min(orig.len());
    for idx in lo..=hi {
        if idx + block.len() > orig.len() {
            break;
        }
        if (0..block.len()).all(|k| eq(&orig[idx + k], &block[k])) {
            return Some(idx);
        }
    }
    for idx in lo..=hi {
        if idx + block.len() > orig.len() {
            break;
        }
        if (0..block.len()).all(|k| eq_trim(&orig[idx + k], &block[k])) {
            return Some(idx);
        }
    }
    None
}

fn tool_apply_patch(cwd: &str, args: &Value) -> String {
    let patch = arg_str(args, "patch");
    if patch.trim().is_empty() {
        return "تعذر: 'patch' مطلوب (unified diff فيه @@ heades).".to_string();
    }
    let path_arg = arg_str(args, "path").trim();
    if path_arg.is_empty() {
        return "تعذر: 'path' مطلوب (مسار الملف الهدف).".to_string();
    }
    let reverse = arg_bool(args, "reverse").unwrap_or(false);
    let check_only = arg_bool(args, "dry_run").unwrap_or(false);

    let full = resolve(cwd, path_arg);
    let original = match fs::read_to_string(&full) {
        Ok(c) => c,
        Err(e) => return format!("تعذر قراءة '{}': {}", path_arg, e),
    };
    let ends_with_newline = original.ends_with('\n');
    let mut work: Vec<String> = original.lines().map(|s| s.to_string()).collect();

    let mut hunks = match parse_hunks(patch) {
        Ok(h) => h,
        Err(e) => return format!("تعذر تحليل الباتش: {}", e),
    };
    if reverse {
        for h in hunks.iter_mut() {
            std::mem::swap(&mut h.old_start, &mut h.new_start);
            std::mem::swap(&mut h.old_len, &mut h.new_len);
            for pair in h.lines.iter_mut() {
                if pair.0 == '+' {
                    pair.0 = '-';
                } else if pair.0 == '-' {
                    pair.0 = '+';
                }
            }
        }
    }
    hunks.sort_by_key(|h| h.old_start);

    let mut applied = 0usize;
    for (n, h) in hunks.iter().enumerate() {
        let old_block = block_of(h, '-');
        let new_block = block_of(h, '+');
        let target = if h.old_len == 0 {
            h.old_start
        } else {
            h.old_start.saturating_sub(1)
        };
        let idx = match find_block(&work, &old_block, target) {
            Some(i) => i,
            None => {
                return format!(
                    "فشل — لم أجد كتلة hunk #{} (أسطر {},{}) في الملف. لم يُكتب أي تغيير (ذرّي).",
                    n + 1,
                    h.old_start,
                    h.old_len
                )
            }
        };
        let end = idx + old_block.len();
        work.splice(idx..end, new_block);
        applied += 1;
    }

    let mut result = work.join("\n");
    if ends_with_newline {
        result.push('\n');
    }

    if check_only {
        return format!(
            "✔ جاهز للتطبيق: {} hunk على '{}' (dry_run — لم يُكتب شيء).",
            applied, path_arg
        );
    }

    let backup = create_file_backup(cwd, &full, "apply_patch");
    if let Err(e) = write_atomic(&full, &result) {
        return format!("تعذر الكتابة إلى '{}': {}", path_arg, e);
    }
    record_touched_file(cwd, &full.to_string_lossy());

    format!(
        "✔ طُبِّق {} hunk على '{}' ({} سطر ← {} سطر).{}",
        applied,
        path_arg,
        original.lines().count(),
        result.lines().count(),
        backup
            .map(|b| format!(" نسخة احتياطية: {}", b))
            .unwrap_or_default()
    )
}

// ==================================================================
// 5) fetch_url
// ==================================================================

fn clean_html(html: &str) -> String {
    let mut s = html.to_string();
    for tag in ["script", "style", "noscript", "svg", "iframe", "template"] {
        if let Ok(re) = Regex::new(&format!(r"(?is)<{t}[^>]*>.*?</{t}\s*>", t = tag)) {
            s = re.replace_all(&s, " ").to_string();
        }
    }
    if let Ok(re) = Regex::new(
        r"(?i)</?(p|div|br|li|tr|td|th|h[1-6]|section|article|header|footer|nav|table|ul|ol|pre|blockquote|hr)[^>]*/?>",
    ) {
        s = re.replace_all(&s, "\n").to_string();
    }
    if let Ok(re) = Regex::new(r"(?s)<!--.*?-->") {
        s = re.replace_all(&s, "").to_string();
    }
    if let Ok(re) = Regex::new(r"(?s)<[^>]+>") {
        s = re.replace_all(&s, "").to_string();
    }
    let unescapes = [
        ("&nbsp;", " "),
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
        ("&mdash;", "—"),
        ("&ndash;", "–"),
        ("&hellip;", "…"),
    ];
    for (a, b) in unescapes {
        s = s.replace(a, b);
    }
    if let Ok(re) = Regex::new(r"[ \t\u{00A0}\u{200B}]+") {
        s = re.replace_all(&s, " ").to_string();
    }
    if let Ok(re) = Regex::new(r"\n[ \t]*\n(?:[ \t]*\n)+") {
        s = re.replace_all(&s, "\n\n").to_string();
    }
    s.trim().to_string()
}

async fn tool_fetch_url(
    client: &Client,
    cwd: &str,
    args: &Value,
    default_timeout_secs: u64,
) -> String {
    let url = arg_str(args, "url").trim();
    if url.is_empty() {
        return "تعذر: 'url' مطلوب.".to_string();
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return "تعذر: الرابط يجب أن يبدأ بـ http:// أو https://".to_string();
    }

    let method_name = blank(arg_str(args, "method"), "GET").to_uppercase();
    let method = match Method::from_bytes(method_name.as_bytes()) {
        Ok(m) => m,
        Err(_) => return format!("تعذر: طريقة HTTP غير مدعومة '{}'.", method_name),
    };

    let timeout_secs = arg_usize(args, "timeout_secs")
        .map(|n| n as u64)
        .unwrap_or(default_timeout_secs.max(30))
        .min(300);

    let mut req = client
        .request(method.clone(), url)
        .timeout(Duration::from_secs(timeout_secs))
        .header("User-Agent", "BOURN/1.1 (+fetch_url)");

    if let Some(hdrs) = args.get("headers") {
        if let Some(obj) = hdrs.as_object() {
            for (k, v) in obj {
                let val = v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string());
                req = req.header(k.as_str(), val);
            }
        } else if let Some(s) = hdrs.as_str() {
            for line in s.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    req = req.header(k.trim(), v.trim());
                }
            }
        }
    }

    if let Some(json_body) = args.get("json") {
        if !json_body.is_null() {
            req = req.json(json_body);
        }
    } else {
        let body = arg_str(args, "body");
        if !body.is_empty() {
            req = req.body(body.to_string());
        }
    }
    if let Some(form) = args.get("form").and_then(|v| v.as_object()) {
        let pairs: Vec<(String, String)> = form
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string()),
                )
            })
            .collect();
        req = req.form(&pairs);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => return format!("تعذر الاتصال بـ '{}': {}", url, e),
    };

    let status = resp.status();
    let final_url = resp.url().to_string();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp.text().await.unwrap_or_default();

    let is_html = content_type.contains("html")
        || body.trim_start().to_lowercase().starts_with("<!doctype")
        || body.trim_start().starts_with("<html");

    let wants_raw = matches!(arg_str(args, "as"), "raw" | "html");
    let cleaned = if is_html && !wants_raw {
        clean_html(&body)
    } else {
        body.clone()
    };

    let mut note = String::new();
    if let Some(save_to) = args
        .get("save_to")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let target = resolve(cwd, save_to);
        let payload = if args.get("save_raw").and_then(|v| v.as_bool()).unwrap_or(false) {
            &body
        } else {
            &cleaned
        };
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        match fs::write(&target, payload) {
            Ok(_) => {
                record_touched_file(cwd, &target.to_string_lossy());
                note = format!("\n[حُفظ الرد في: {} ({} بايت)]", save_to, payload.len());
            }
            Err(e) => note = format!("\n[تعذر الحفظ في {}: {}]", save_to, e),
        }
    }

    let offset = arg_usize(args, "offset").unwrap_or(0);
    let limit = arg_usize(args, "limit").unwrap_or(20_000).min(HARD_MAX_CHARS);
    let chars: Vec<char> = cleaned.chars().collect();
    let total = chars.len();
    let start = offset.min(total);
    let end = (start + limit).min(total);
    let slice: String = chars[start..end].iter().collect();

    let body_out = if is_html && !wants_raw {
        slice
    } else {
        slice
    };

    let tail = if end < total {
        format!(
            "\n\n… [عرض {}-{} من {} حرف — استخدم offset={} للبقية]",
            start, end, total, end
        )
    } else {
        String::new()
    };

    format!(
        "HTTP {} | {} | {} بايت{}\nURL النهائي: {}\n\n{}{}",
        status.as_u16(),
        blank(&content_type, "unknown"),
        body.len(),
        note,
        final_url,
        body_out,
        tail
    )
}

// ==================================================================
// 6) json_query
// ==================================================================

enum Seg {
    Key(String),
    Index(usize),
    All,
}

fn parse_json_path(q: &str) -> Vec<Seg> {
    let mut segs = Vec::new();
    let chars: Vec<char> = q.trim().chars().collect();
    let mut i = 0usize;
    let mut buf = String::new();
    let flush = |buf: &mut String, segs: &mut Vec<Seg>| {
        if !buf.is_empty() {
            segs.push(Seg::Key(std::mem::take(buf)));
        }
    };
    while i < chars.len() {
        match chars[i] {
            '.' => {
                flush(&mut buf, &mut segs);
                i += 1;
            }
            '[' => {
                flush(&mut buf, &mut segs);
                let mut inner = String::new();
                i += 1;
                while i < chars.len() && chars[i] != ']' {
                    inner.push(chars[i]);
                    i += 1;
                }
                i += 1; // skip ]
                if inner.trim() == "*" {
                    segs.push(Seg::All);
                } else if let Ok(n) = inner.trim().parse::<usize>() {
                    segs.push(Seg::Index(n));
                } else if let Some(k) = inner.trim().strip_prefix('"') {
                    segs.push(Seg::Key(k.trim_end_matches('"').to_string()));
                }
            }
            c => {
                buf.push(c);
                i += 1;
            }
        }
    }
    flush(&mut buf, &mut segs);
    segs
}

fn json_walk(values: Vec<Value>, segs: &[Seg]) -> Vec<Value> {
    if segs.is_empty() {
        return values;
    }
    let seg = &segs[0];
    let rest = &segs[1..];
    let mut next: Vec<Value> = Vec::new();
    for v in values {
        match seg {
            Seg::Key(k) => {
                if let Some(child) = v.get(k.as_str()) {
                    next.push(child.clone());
                }
            }
            Seg::Index(n) => {
                if let Some(child) = v.get(*n) {
                    next.push(child.clone());
                }
            }
            Seg::All => match v {
                Value::Array(arr) => next.extend(arr.iter().cloned()),
                Value::Object(map) => next.extend(map.values().cloned()),
                other => next.push(other.clone()),
            },
        }
    }
    json_walk(next, rest)
}

async fn tool_json_query(client: &Client, cwd: &str, args: &Value) -> String {
    let query = arg_str(args, "query").trim().to_string();
    let raw = arg_str(args, "json");
    let source_path = arg_str(args, "path").trim();
    let url = arg_str(args, "url").trim();

    let text = if !raw.trim().is_empty() {
        raw.to_string()
    } else if !source_path.is_empty() {
        match fs::read_to_string(resolve(cwd, source_path)) {
            Ok(c) => c,
            Err(e) => return format!("تعذر قراءة '{}': {}", source_path, e),
        }
    } else if !url.is_empty() {
        match client.get(url).send().await {
            Ok(r) => r.text().await.unwrap_or_default(),
            Err(e) => return format!("تعذر جلب '{}': {}", url, e),
        }
    } else {
        return "تعذر: مرّر 'path' (ملف) أو 'url' أو 'json' (نص مباشر).".to_string();
    };

    let root: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => return format!("تعذر تحليل JSON: {}", e),
    };

    let result: Value = if query.is_empty() || query == "." {
        root
    } else {
        let segs = parse_json_path(&query);
        let hits = json_walk(vec![root], &segs);
        match hits.len() {
            0 => return format!("لا نتيجة للمسار '{}' (عدد العناصر 0).", query),
            1 => hits.into_iter().next().unwrap(),
            _ => Value::Array(hits),
        }
    };

    let max_chars = arg_usize(args, "max_chars").unwrap_or(50_000).min(HARD_MAX_CHARS);
    let rendered = serde_json::to_string_pretty(&result).unwrap_or_else(|_| "null".to_string());
    let kind = match &result {
        Value::Object(m) => format!("كائن ({} مفتاح)", m.len()),
        Value::Array(a) => format!("مصفوفة ({} عنصر)", a.len()),
        Value::String(_) => "نص".to_string(),
        Value::Number(_) => "رقم".to_string(),
        Value::Bool(_) => "منطقي".to_string(),
        Value::Null => "null".to_string(),
    };
    clamp_chars(
        format!("نتيجة '{}' → {}\n\n{}", blank(&query, "."), kind, rendered),
        max_chars,
    )
}

// ==================================================================
// 7) diff_files
// ==================================================================

fn lcs_ops<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(char, usize, usize)> {
    let n = a.len();
    let m = b.len();
    let w = m + 1;
    let mut dp = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * w + j] = if a[i] == b[j] {
                dp[(i + 1) * w + j + 1] + 1
            } else {
                dp[(i + 1) * w + j].max(dp[i * w + j + 1])
            };
        }
    }
    let mut ops = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push((' ', i, j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * w + j] >= dp[i * w + j + 1] {
            ops.push(('-', i, j));
            i += 1;
        } else {
            ops.push(('+', i, j));
            j += 1;
        }
    }
    while i < n {
        ops.push(('-', i, j));
        i += 1;
    }
    while j < m {
        ops.push(('+', i, j));
        j += 1;
    }
    ops
}

fn unified_diff(a_name: &str, a: &[&str], b_name: &str, b: &[&str], ctx: usize) -> String {
    if a == b {
        return format!("لا فرق بين '{}' و'{}' ({} سطر).", a_name, b_name, a.len());
    }
    if a.len().saturating_mul(b.len()) > 16_000_000 {
        return format!(
            "الملفان كبيران ({}/{} سطر) — الفرق الحسابي مكلف. استخدم `diff -u` خارجيًا.",
            a.len(),
            b.len()
        );
    }
    let ops = lcs_ops(a, b);

    let mut a_no = vec![1usize; ops.len() + 1];
    let mut b_no = vec![1usize; ops.len() + 1];
    let (mut ai, mut bi) = (1usize, 1usize);
    for (k, op) in ops.iter().enumerate() {
        a_no[k] = ai;
        b_no[k] = bi;
        match op.0 {
            ' ' => {
                ai += 1;
                bi += 1;
            }
            '-' => ai += 1,
            _ => bi += 1,
        }
    }
    a_no[ops.len()] = ai;
    b_no[ops.len()] = bi;

    let changes: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| op.0 != ' ')
        .map(|(k, _)| k)
        .collect();

    let mut out = format!("--- {}\n+++ {}\n", a_name, b_name);
    let mut idx = 0usize;
    while idx < changes.len() {
        let start = changes[idx].saturating_sub(ctx);
        let mut end = changes[idx];
        while idx + 1 < changes.len() && changes[idx + 1] <= end + ctx * 2 + 1 {
            idx += 1;
            end = changes[idx];
        }
        let end = (end + ctx + 1).min(ops.len());
        idx += 1;

        let slice = &ops[start..end];
        let old_count = slice.iter().filter(|o| o.0 != '+').count();
        let new_count = slice.iter().filter(|o| o.0 != '-').count();
        let old_start = if old_count == 0 {
            a_no[start].saturating_sub(1)
        } else {
            a_no[start]
        };
        let new_start = if new_count == 0 {
            b_no[start].saturating_sub(1)
        } else {
            b_no[start]
        };
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            old_start, old_count, new_start, new_count
        ));
        for op in slice {
            match op.0 {
                ' ' => out.push_str(&format!(" {}\n", a[op.1])),
                '-' => out.push_str(&format!("-{}\n", a[op.1])),
                _ => out.push_str(&format!("+{}\n", b[op.2])),
            }
        }
    }
    out
}

fn git_show(cwd: &str, rev: &str, path: &str) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .arg("show")
        .arg(format!("{}:{}", rev, path))
        .output()
        .map_err(|e| format!("تعذر تشغيل git: {}", e))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("git show فشل: {}", err));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

async fn tool_diff_files(cwd: &str, args: &Value) -> String {
    let a_arg = arg_str(args, "a").trim();
    let b_arg = arg_str(args, "b").trim();
    let path_arg = arg_str(args, "path").trim();
    let rev = blank(arg_str(args, "rev"), "HEAD~1");
    let ctx = arg_usize(args, "context").unwrap_or(3).min(20);

    let (a_name, b_name, a_text, b_text) = if !path_arg.is_empty() && b_arg.is_empty() {
        let old = match git_show(cwd, rev, path_arg) {
            Ok(c) => c,
            Err(e) => return format!("{}", e),
        };
        let new = match fs::read_to_string(resolve(cwd, path_arg)) {
            Ok(c) => c,
            Err(e) => return format!("تعذر قراءة '{}': {}", path_arg, e),
        };
        (
            format!("{}/{}", rev, path_arg),
            path_arg.to_string(),
            old,
            new,
        )
    } else if !a_arg.is_empty() && !b_arg.is_empty() {
        let old = match fs::read_to_string(resolve(cwd, a_arg)) {
            Ok(c) => c,
            Err(e) => return format!("تعذر قراءة '{}': {}", a_arg, e),
        };
        let new = match fs::read_to_string(resolve(cwd, b_arg)) {
            Ok(c) => c,
            Err(e) => return format!("تعذر قراءة '{}': {}", b_arg, e),
        };
        (a_arg.to_string(), b_arg.to_string(), old, new)
    } else {
        return "تعذر: مرّر 'a' و'b' (ملفان) أو 'path' وحده لمقارنته بـrev (افتراضي HEAD~1).".to_string();
    };

    let a_lines: Vec<&str> = a_text.lines().collect();
    let b_lines: Vec<&str> = b_text.lines().collect();
    let diff = unified_diff(&a_name, &a_lines, &b_name, &b_lines, ctx);
    let max_chars = arg_usize(args, "max_chars").unwrap_or(100_000).min(HARD_MAX_CHARS);
    clamp_chars(diff, max_chars)
}
