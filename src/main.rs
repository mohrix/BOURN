#![recursion_limit = "256"]

mod gateway;
mod insta;
mod mcp;
mod memory;
mod prompt;
mod tools;
mod tools_ext;
mod ui;

use crate::gateway::{ask_server_gateway_custom, ask_with_spinner_tools};
use crate::mcp::global_mcp;
use crate::memory::{
    now_epoch,
    clear_project_session, compact_history_1m, compute_last_backup_diff, current_cwd,
    effective_context_budget_tokens, ensure_alternating_history, estimate_history_tokens,
    evolution_counts, export_session_markdown, extract_skill_description, list_all_project_sessions,
    list_installed_skills, list_project_backups, load_bootstrap_context, load_config,
    load_evolution_summary, load_project_checkpoint, load_project_session, bourn_home_dir,
    record_evolution, record_goal, redact_secrets, refresh_bootstrap_in_history, save_config,
    save_project_session, search_memory, undo_last_file_change, write_atomic,
    MODEL_MAX_TOKENS,
};
use crate::prompt::{
    tool_declarations, tool_declarations_read_only, tool_declarations_with_mcp, SYSTEM_PROMPT,
};
use crate::tools::{
    build_media_inline_part, detect_media_mime, execute_tool_call, execute_tool_call_rich,
    is_read_only_tool_call, tool_manage_background, AutonomyMode, StepItem, ToolCall,
};
use crate::ui::{
    format_display_message, format_tok_count, print_banner, print_cli_usage,
    print_formatted_reply, print_help, print_tool_card, AMBER, BOLD, CORAL, CYAN, DIM, GREEN, RED,
    ROSE, RST,
};
use regex::Regex;
use reqwest::Client;
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::validate::Validator;
use rustyline::{Context, Editor, Helper};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
use tokio::task::JoinSet;

const SLASH_COMMANDS: &[&str] = &[
    "/help",
    "/status",
    "/keys",
    "/checkpoint",
    "/new",
    "/clear",
    "/sessions",
    "/export",
    "/mode hybrid",
    "/mode supervised",
    "/mode autonomous",
    "/mode root",
    "/harness bourn",
    "/harness freehand",
    "/freehand",
    "/model",
    "/provider",
    "/insta",
    "/magic",
    "/memory",
    "/mcp",
    "/skills",
    "/diff",
    "/undo",
    "/bg",
    "/compact",
    "/evolve",
    "/debug",
    "exit",
];

struct MaqamHelper {
    cwd: String,
}

impl Helper for MaqamHelper {}
impl Hinter for MaqamHelper {
    type Hint = String;
}
impl Highlighter for MaqamHelper {}
impl Validator for MaqamHelper {}

impl Completer for MaqamHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let prefix = &line[..pos];
        if prefix.starts_with('/') && !prefix.contains(' ') {
            let matches: Vec<Pair> = SLASH_COMMANDS
                .iter()
                .filter(|c| c.starts_with(prefix))
                .map(|c| Pair {
                    display: (*c).to_string(),
                    replacement: (*c).to_string(),
                })
                .collect();
            return Ok((0, matches));
        }

        let token_start = prefix
            .rfind(|c: char| c.is_whitespace())
            .map(|i| i + 1)
            .unwrap_or(0);
        let token = &prefix[token_start..];
        let (has_at, path_part) = if let Some(rest) = token.strip_prefix('@') {
            (true, rest)
        } else {
            (false, token)
        };

        if !has_at && !path_part.contains('/') && path_part.is_empty() {
            return Ok((pos, Vec::new()));
        }

        let (dir_str, file_prefix) = match path_part.rfind('/') {
            Some(idx) => (&path_part[..=idx], &path_part[idx + 1..]),
            None => ("", path_part),
        };
        let search_dir = if dir_str.is_empty() {
            Path::new(&self.cwd).to_path_buf()
        } else if Path::new(dir_str).is_absolute() {
            Path::new(dir_str).to_path_buf()
        } else {
            Path::new(&self.cwd).join(dir_str)
        };

        let mut matches = Vec::new();
        if let Ok(entries) = fs::read_dir(&search_dir) {
            for e in entries.flatten().take(120) {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.') && !file_prefix.starts_with('.') {
                    continue;
                }
                if name.starts_with(file_prefix) {
                    let is_dir = e.path().is_dir();
                    let full_rel = format!(
                        "{}{}{}{}",
                        if has_at { "@" } else { "" },
                        dir_str,
                        name,
                        if is_dir { "/" } else { "" }
                    );
                    matches.push(Pair {
                        display: format!("{}{}", name, if is_dir { "/" } else { "" }),
                        replacement: full_rel,
                    });
                }
            }
        }
        matches.sort_by(|a, b| a.display.cmp(&b.display));
        Ok((token_start, matches))
    }
}

fn resolve_mention_path(cwd: &str, raw_rel: &str) -> std::path::PathBuf {
    if Path::new(raw_rel).is_absolute() {
        Path::new(raw_rel).to_path_buf()
    } else {
        Path::new(cwd).join(raw_rel)
    }
}

fn expand_at_file_mentions(cwd: &str, input: &str) -> String {
    let re = Regex::new(r"@([^\s,;]+)").unwrap();
    let mut attachments = Vec::new();
    for cap in re.captures_iter(input) {
        let raw_rel = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        if raw_rel.is_empty() {
            continue;
        }
        let p = resolve_mention_path(cwd, raw_rel);
        if p.is_file() {
            let p_str = p.to_string_lossy();
            if detect_media_mime(&p_str).is_some() {
                continue;
            }
            if let Ok(content) = fs::read_to_string(&p) {
                let snippet: String = redact_secrets(&content).chars().take(12_000).collect();
                attachments.push(format!(
                    "<attached_file path=\"{}\">\n{}\n</attached_file>",
                    p.display(),
                    snippet
                ));
            }
        }
        if attachments.len() >= 4 {
            break;
        }
    }
    if attachments.is_empty() {
        input.to_string()
    } else {
        format!("{}\n\n{}", input, attachments.join("\n\n"))
    }
}

fn prepare_user_prompt_and_media(
    cwd: &str,
    input: &str,
    cli_attachments: &[String],
) -> (String, Vec<Value>) {
    let expanded_text = expand_at_file_mentions(cwd, input);
    let mut candidate_paths: Vec<String> = Vec::new();
    for raw in cli_attachments {
        let p = resolve_mention_path(cwd, raw.trim());
        let s = p.to_string_lossy().to_string();
        if !candidate_paths.contains(&s) {
            candidate_paths.push(s);
        }
    }
    let re = Regex::new(r"@([^\s,;]+)").unwrap();
    for cap in re.captures_iter(input) {
        let raw_rel = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        if raw_rel.is_empty() {
            continue;
        }
        let p = resolve_mention_path(cwd, raw_rel);
        let s = p.to_string_lossy().to_string();
        if p.is_file() && detect_media_mime(&s).is_some() && !candidate_paths.contains(&s) {
            candidate_paths.push(s);
        }
    }

    let mut notes = Vec::new();
    let mut media_parts = Vec::new();
    for path in candidate_paths.into_iter().take(4) {
        match build_media_inline_part(&path) {
            Ok((mime, part, size)) => {
                notes.push(format!(
                    "<attached_media path=\"{}\" mime=\"{}\" size_kb=\"{:.1}\" status=\"loaded\" />",
                    path,
                    mime,
                    size as f64 / 1024.0
                ));
                media_parts.push(part);
            }
            Err(err) => {
                notes.push(format!(
                    "<attached_media path=\"{}\" status=\"metadata_only\" note=\"{}\" />",
                    path, err
                ));
            }
        }
    }

    if notes.is_empty() {
        (expanded_text, media_parts)
    } else {
        (format!("{}\n\n{}", expanded_text, notes.join("\n")), media_parts)
    }
}

struct CliOptions {
    mode: Option<AutonomyMode>,
    force_new: bool,
    heavy: bool,
    auto_continue: bool,
    one_shot_prompt: Option<String>,
    attachments: Vec<String>,
    harness: String,
    cwd_override: Option<String>,
    model_override: Option<String>,
    max_steps: Option<usize>,
    url_override: Option<String>,
    token_override: Option<String>,
    provider_url: Option<String>,
    provider_key: Option<String>,
    provider_model: Option<String>,
    import_keys: Option<(String, String)>,
    show_help: bool,
    show_version: bool,
    mcp_status: bool,
    list_skills_only: bool,
}

fn parse_cli_args(args: &[String]) -> Result<CliOptions, String> {
    let mut opts = CliOptions {
        mode: None,
        force_new: false,
        heavy: false,
        auto_continue: false,
        one_shot_prompt: None,
        attachments: Vec::new(),
        harness: "bourn".to_string(),
        cwd_override: None,
        model_override: None,
        max_steps: None,
        url_override: None,
        token_override: None,
        provider_url: None,
        provider_key: None,
        provider_model: None,
        import_keys: None,
        show_help: false,
        show_version: false,
        mcp_status: false,
        list_skills_only: false,
    };

    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => opts.show_help = true,
            "-V" | "--version" => opts.show_version = true,
            "--mcp-status" => opts.mcp_status = true,
            "--skills" => opts.list_skills_only = true,
            "-n" | "--new" => opts.force_new = true,
            "--heavy" => {
                opts.heavy = true;
                opts.auto_continue = true;
            }
            "--auto-continue" => opts.auto_continue = true,
            "-y" | "--auto-approve" | "--autonomous" => opts.mode = Some(AutonomyMode::Autonomous),
            "--supervised" => opts.mode = Some(AutonomyMode::Supervised),
            "--hybrid" => opts.mode = Some(AutonomyMode::Hybrid),
            "--root" => opts.mode = Some(AutonomyMode::Root),
            "--import-keys" => {
                if i + 2 >= args.len() {
                    return Err("الخيار --import-keys يتطلب <provider|auto> <file>.".to_string());
                }
                opts.import_keys = Some((args[i + 1].clone(), args[i + 2].clone()));
                i += 2;
            }
            "-p" | "--prompt" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار -p/--prompt يتطلب نص الطلب.".to_string());
                }
                opts.one_shot_prompt = Some(args[i].clone());
            }
            "--attach" | "--media" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار --attach يتطلب مسار الملف.".to_string());
                }
                opts.attachments.push(args[i].clone());
            }
            "--freehand" => {
                opts.harness = "freehand".to_string();
            }
            "--harness" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار --harness يتطلب bourn أو freehand.".to_string());
                }
                let h = args[i].trim().to_ascii_lowercase();
                if h != "bourn" && h != "freehand" {
                    return Err(format!("محرك غير مدعوم '{}': استخدم bourn أو freehand.", args[i]));
                }
                opts.harness = h;
            }
            "-C" | "--cwd" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار -C/--cwd يتطلب مسار المجلد.".to_string());
                }
                opts.cwd_override = Some(args[i].clone());
            }
            "-m" | "--model" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار -m/--model يتطلب اسم النموذج.".to_string());
                }
                opts.model_override = Some(args[i].clone());
            }
            "--max-steps" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار --max-steps يتطلب رقماً.".to_string());
                }
                let n: usize = args[i]
                    .parse()
                    .map_err(|_| format!("قيمة غير صالحة لـ --max-steps: '{}'", args[i]))?;
                opts.max_steps = Some(n.max(1));
            }
            "--url" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار --url يتطلب رابط البوابة.".to_string());
                }
                opts.url_override = Some(args[i].clone());
            }
            "--provider-url" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار --provider-url يتطلب رابط المزود.".to_string());
                }
                opts.provider_url = Some(args[i].clone());
            }
            "--provider-key" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار --provider-key يتطلب مفتاح API.".to_string());
                }
                opts.provider_key = Some(args[i].clone());
            }
            "--provider-model" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار --provider-model يتطلب اسم النموذج.".to_string());
                }
                opts.provider_model = Some(args[i].clone());
            }
            "--token" => {
                i += 1;
                if i >= args.len() {
                    return Err("الخيار --token يتطلب قيمة التوكن.".to_string());
                }
                opts.token_override = Some(args[i].clone());
            }
            other => {
                return Err(format!("خيار غير معروف: '{}' (استخدم --help).", other));
            }
        }
        i += 1;
    }
    Ok(opts)
}

fn parse_mode_str(s: &str) -> AutonomyMode {
    match s.trim().to_lowercase().as_str() {
        "supervised" => AutonomyMode::Supervised,
        "autonomous" | "auto" => AutonomyMode::Autonomous,
        "root" => AutonomyMode::Root,
        _ => AutonomyMode::Hybrid,
    }
}

fn run_freehand_cli(
    cwd: &str,
    prompt: &str,
    model_override: Option<&str>,
    force_new: bool,
    attachments: &[String],
) -> i32 {
    let bin = if Path::new("/usr/local/bin/freehand").exists() {
        "/usr/local/bin/freehand"
    } else {
        "freehand"
    };
    let mut final_prompt = prompt.to_string();
    if !attachments.is_empty() {
        let mut lines = Vec::new();
        for a in attachments {
            let p = resolve_mention_path(cwd, a.trim());
            lines.push(format!("- {}", p.display()));
        }
        final_prompt.push_str(&format!("\n\nAttached files:\n{}", lines.join("\n")));
    }
    let mut cmd = Command::new(bin);
    cmd.current_dir(cwd);
    if !force_new {
        cmd.arg("-c");
    }
    if let Some(m) = model_override.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--model").arg(m);
    }
    cmd.arg("-p").arg(&final_prompt);
    match cmd.status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("{}تعذر تشغيل FreeHand: {}{}", RED, e, RST);
            1
        }
    }
}

struct TurnCtx<'a> {
    client: &'a Client,
    api_url: &'a str,
    server_token: &'a str,
    provider_url: &'a str,
    provider_key: &'a str,
    provider_model: &'a str,
    model_override: &'a mut Option<String>,
    cwd: &'a str,
    mode: &'a mut AutonomyMode,
    execute_timeout_secs: u64,
    max_steps: usize,
    auto_continue: bool,
    show_thought: bool,
    interactive: bool,
}

async fn run_subagent_task(
    client: &Client,
    api_url: &str,
    server_token: &str,
    model_override: Option<&str>,
    cwd: &str,
    mode: &mut AutonomyMode,
    execute_timeout_secs: u64,
    interactive: bool,
    role: &str,
    task: &str,
    read_only_req: bool,
) -> String {
    let effective_ro = read_only_req || (*mode != AutonomyMode::Autonomous && *mode != AutonomyMode::Root);
    let decls = if effective_ro {
        tool_declarations_read_only()
    } else {
        tool_declarations()
    };
    let sub_prompt = format!(
        "{}\n\nأنت الآن وكيل فرعي بدور [{}] تعمل داخل مساحة معزولة.\nركّز فقط على إنجاز المهمة الموكلة لك بدقة عبر الأدوات ثم قدّم تقريراً تقنياً موجزاً وموثقاً بمسارات الملفات والأرقام الفعلية.",
        SYSTEM_PROMPT, role
    );
    let mut sub_hist = vec![json!({
        "role": "user",
        "parts": [{
            "text": format!("مجلد العمل: {}\nالمهمة المطلوبة:\n{}", cwd, task)
        }]
    })];

    print_tool_card(
        "Subagent",
        &format!("{} ({})", role, if effective_ro { "read-only" } else { "full" }),
        "Started isolated subagent (max 20 steps)...",
        false,
    );

    let mut sub_steps: Option<Vec<StepItem>> = None;
    for _ in 0..20 {
        compact_history_1m(&mut sub_hist, 250_000);
        match ask_server_gateway_custom(
            client,
            api_url,
            server_token,
            model_override,
            &sub_hist,
            &sub_prompt,
            decls.clone(),
        )
        .await
        {
            Ok(turn) => {
                sub_hist.push(json!({
                    "role": "model",
                    "parts": turn.raw_parts
                }));
                if turn.tool_calls.is_empty() {
                    let report = format_display_message(&turn.text);
                    print_tool_card(
                        "Subagent",
                        role,
                        &format!("Completed ({} chars)", report.len()),
                        false,
                    );
                    return format!("[تقرير الوكيل الفرعي - {}]:\n{}", role, report);
                }

                let mut resp_parts = Vec::with_capacity(turn.tool_calls.len());
                for call in &turn.tool_calls {
                    if call.name == "invoke_subagent" {
                        resp_parts.push(json!({
                            "functionResponse": {
                                "name": "invoke_subagent",
                                "response": {"result": "ممنوع إطلاق وكيل فرعي متداخل."}
                            }
                        }));
                        continue;
                    }
                    let out = execute_tool_call(
                        client,
                        cwd,
                        call,
                        mode,
                        execute_timeout_secs,
                        interactive,
                        &mut sub_steps,
                    )
                    .await;
                    resp_parts.push(json!({
                        "functionResponse": {
                            "name": call.name,
                            "response": {"result": out}
                        }
                    }));
                }
                sub_hist.push(json!({
                    "role": "user",
                    "parts": resp_parts
                }));
            }
            Err(e) => {
                let err_msg = format!("فشل الوكيل الفرعي [{}]: {}", role, e);
                print_tool_card("Subagent", role, &err_msg, true);
                return err_msg;
            }
        }
    }

    "بلغ الوكيل الفرعي الحد الأقصى (20 خطوة) دون خلاصة نهائية.".to_string()
}

async fn execute_batch_calls(
    ctx: &mut TurnCtx<'_>,
    calls: &[ToolCall],
    last_printed_steps: &mut Option<Vec<StepItem>>,
    tools_used: &mut Vec<String>,
    repeat_count: usize,
) -> Option<Vec<Value>> {
    let all_ro_subagents = calls.len() > 1
        && calls.iter().all(|c| {
            c.name == "invoke_subagent"
                && c.args
                    .get("read_only")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true)
        });

    if all_ro_subagents {
        let mut set = JoinSet::new();
        for (idx, call) in calls.iter().cloned().enumerate() {
            tools_used.push(call.name.clone());
            let client = ctx.client.clone();
            let api_url = ctx.api_url.to_string();
            let token = ctx.server_token.to_string();
            let model_ov = ctx.model_override.as_ref().map(|s| s.to_string());
            let cwd = ctx.cwd.to_string();
            let mut mode_copy = *ctx.mode;
            let t_secs = ctx.execute_timeout_secs;
            let interactive = ctx.interactive;
            let role = call
                .args
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("Researcher")
                .to_string();
            let task = call
                .args
                .get("task")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            set.spawn(async move {
                let out = run_subagent_task(
                    &client,
                    &api_url,
                    &token,
                    model_ov.as_deref(),
                    &cwd,
                    &mut mode_copy,
                    t_secs,
                    interactive,
                    &role,
                    &task,
                    true,
                )
                .await;
                (idx, out)
            });
        }
        let mut indexed: Vec<(usize, String)> = Vec::with_capacity(calls.len());
        loop {
            tokio::select! {
                res = set.join_next() => {
                    match res {
                        Some(Ok(item)) => indexed.push(item),
                        Some(Err(e)) => indexed.push((indexed.len(), format!("فشل وكيل فرعي متوازٍ: {}", e))),
                        None => break,
                    }
                }
                _ = tokio::signal::ctrl_c() => {
                    set.abort_all();
                    return None;
                }
            }
        }
        indexed.sort_by_key(|x| x.0);
        let parts = indexed
            .into_iter()
            .map(|(_, out)| {
                json!({
                    "functionResponse": {
                        "name": "invoke_subagent",
                        "response": { "result": out }
                    }
                })
            })
            .collect();
        return Some(parts);
    }

    let mut response_parts: Vec<Value> = Vec::with_capacity(calls.len());
    let mut i = 0usize;
    while i < calls.len() {
        if is_read_only_tool_call(ctx.cwd, &calls[i]) {
            let mut j = i + 1;
            while j < calls.len() && is_read_only_tool_call(ctx.cwd, &calls[j]) {
                j += 1;
            }
            if j - i > 1 {
                let mut set = JoinSet::new();
                for (offset, call) in calls[i..j].iter().cloned().enumerate() {
                    tools_used.push(call.name.clone());
                    let client = ctx.client.clone();
                    let cwd = ctx.cwd.to_string();
                    let mut mode_copy = *ctx.mode;
                    let t_secs = ctx.execute_timeout_secs;
                    let interactive = ctx.interactive;
                    set.spawn(async move {
                        let mut dummy_steps = None;
                        let (out, extra_parts) = execute_tool_call_rich(
                            &client,
                            &cwd,
                            &call,
                            &mut mode_copy,
                            t_secs,
                            interactive,
                            &mut dummy_steps,
                        )
                        .await;
                        (offset, call.name, out, extra_parts)
                    });
                }
                let mut indexed: Vec<(usize, String, String, Vec<Value>)> =
                    Vec::with_capacity(j - i);
                loop {
                    tokio::select! {
                        res = set.join_next() => {
                            match res {
                                Some(Ok(item)) => indexed.push(item),
                                Some(Err(e)) => indexed.push((indexed.len(), "tool".to_string(), format!("فشل المهمة المتوازية: {}", e), Vec::new())),
                                None => break,
                            }
                        }
                        _ = tokio::signal::ctrl_c() => {
                            set.abort_all();
                            return None;
                        }
                    }
                }
                indexed.sort_by_key(|x| x.0);
                for (_, name, mut out, extra_parts) in indexed {
                    if repeat_count >= 3 {
                        out.push_str("\n\n[تنبيه النظام]: كررت نفس استدعاءات الأدوات 3 مرات متتالية. انتقل لخطوة جديدة أو قدم إجابتك النهائية.");
                    }
                    response_parts.push(json!({
                        "functionResponse": {
                            "name": name,
                            "response": { "result": out }
                        }
                    }));
                    for ep in extra_parts {
                        response_parts.push(ep);
                    }
                }
                i = j;
                continue;
            }
        }

        let call = &calls[i];
        tools_used.push(call.name.clone());
        let (tool_out, extra_parts) = if call.name == "invoke_subagent" {
            let role = call
                .args
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("Researcher");
            let task = call
                .args
                .get("task")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let ro = call
                .args
                .get("read_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let sub_out = tokio::select! {
                out = run_subagent_task(
                    ctx.client,
                    ctx.api_url,
                    ctx.server_token,
                    ctx.model_override.as_deref(),
                    ctx.cwd,
                    ctx.mode,
                    ctx.execute_timeout_secs,
                    ctx.interactive,
                    role,
                    task,
                    ro,
                ) => out,
                _ = tokio::signal::ctrl_c() => return None,
            };
            (sub_out, Vec::new())
        } else {
            let fut = execute_tool_call_rich(
                ctx.client,
                ctx.cwd,
                call,
                ctx.mode,
                ctx.execute_timeout_secs,
                ctx.interactive,
                last_printed_steps,
            );
            tokio::select! {
                res = fut => res,
                _ = tokio::signal::ctrl_c() => return None,
            }
        };

        let mut final_out = tool_out;
        if repeat_count >= 3 {
            final_out.push_str(
                "\n\n[تنبيه النظام]: كررت نفس استدعاء الأداة 3 مرات متتالية. انتقل لخطوة جديدة أو قدم إجابتك النهائية.",
            );
        }

        let looks_failed = final_out.starts_with("تعذر")
            || final_out.starts_with("فشل")
            || final_out.starts_with("لم يُعثر")
            || final_out.starts_with("رفض")
            || final_out.contains("stderr:");
        if looks_failed {
            record_evolution(
                ctx.cwd,
                "failure",
                "Master",
                &call.name,
                &final_out.chars().take(180).collect::<String>(),
            );
        }

        response_parts.push(json!({
            "functionResponse": {
                "name": call.name,
                "response": { "result": final_out }
            }
        }));
        for ep in extra_parts {
            response_parts.push(ep);
        }
        i += 1;
    }
    Some(response_parts)
}

async fn run_agent_turn(
    ctx: &mut TurnCtx<'_>,
    history: &mut Vec<Value>,
    first_turn: &mut bool,
    last_ctx_tokens: &mut usize,
    raw_user_input: &str,
    cli_attachments: &[String],
) {
    let (user_input, media_parts) =
        prepare_user_prompt_and_media(ctx.cwd, raw_user_input, cli_attachments);
    record_goal(ctx.cwd, raw_user_input);
    let prompt_with_ctx = if *first_turn {
        *first_turn = false;
        format!(
            "{}\n\nطلب المستخدم:\n{}",
            load_bootstrap_context(ctx.cwd),
            user_input
        )
    } else {
        refresh_bootstrap_in_history(history, ctx.cwd);
        user_input.clone()
    };

    let mut user_parts = vec![json!({ "text": prompt_with_ctx })];
    user_parts.extend(media_parts);
    history.push(json!({
        "role": "user",
        "parts": user_parts
    }));
    compact_history_1m(history, effective_context_budget_tokens());

    let turn_start = Instant::now();
    let mut tools_used: Vec<String> = Vec::new();
    let mut last_printed_steps: Option<Vec<StepItem>> = None;
    let mut last_batch_sig = String::new();
    let mut repeat_count = 0usize;
    let mut step_limit = ctx.max_steps;
    let mut step = 0usize;

    loop {
        if step >= step_limit {
            if ctx.auto_continue && step_limit < 300 {
                step_limit = (step_limit + 40).min(300);
                println!(
                    "\n{}  ↻ متابعة تلقائية للمهام الثقيلة (الحد الجديد: {} خطوة)...{}",
                    CYAN, step_limit, RST
                );
            } else if ctx.interactive {
                println!(
                    "\n{}⚠ وصلت إلى الحد ({} خطوة) دون إنهاء المهمة.{}",
                    AMBER, step_limit, RST
                );
                print!(
                    "{}[y]{} متابعة (+25 خطوة)  {}[n]{} توقف وحفظ: ",
                    GREEN, RST, RED, RST
                );
                let _ = io::stdout().flush();
                let mut ans = String::new();
                let cont = io::stdin().read_line(&mut ans).is_ok()
                    && matches!(ans.trim().to_lowercase().as_str(), "y" | "yes" | "نعم");
                if cont {
                    step_limit += 25;
                } else {
                    ensure_alternating_history(history);
                    save_project_session(ctx.cwd, history);
                    break;
                }
            } else {
                println!(
                    "\n{}⚠ انتهى الحد الأقصى ({} خطوة) في الوضع غير التفاعلي.{}",
                    AMBER, step_limit, RST
                );
                ensure_alternating_history(history);
                save_project_session(ctx.cwd, history);
                break;
            }
        }

        let spin_label = if step == 0 {
            "BOURN يحلّل الطلب..."
        } else {
            "BOURN ينفّذ ويتحقق..."
        };

        let dyn_tools = tool_declarations_with_mcp(ctx.cwd).await;
        let gw_res = if !ctx.provider_url.trim().is_empty() {
            let model_pick = if ctx.provider_model.trim().is_empty() {
                ctx.model_override.clone().unwrap_or_else(|| "gpt-4o-mini".to_string())
            } else {
                ctx.provider_model.to_string()
            };
            tokio::select! {
                res = crate::gateway::ask_direct_provider(
                    ctx.client,
                    ctx.provider_url,
                    ctx.provider_key,
                    &model_pick,
                    history,
                    crate::prompt::SYSTEM_PROMPT,
                    &dyn_tools,
                ) => Some(res),
                _ = tokio::signal::ctrl_c() => None,
            }
        } else {
            let model_ref = ctx.model_override.as_deref();
            tokio::select! {
                res = ask_with_spinner_tools(
                    ctx.client,
                    ctx.api_url,
                    ctx.server_token,
                    model_ref,
                    history,
                    spin_label,
                    dyn_tools,
                ) => Some(res),
                _ = tokio::signal::ctrl_c() => None,
            }
        };

        let Some(gw_outcome) = gw_res else {
            println!(
                "\n{}⚠ تم إيقاف المهمة بواسطة المستخدم (Ctrl+C).{}",
                AMBER, RST
            );
            ensure_alternating_history(history);
            save_project_session(ctx.cwd, history);
            break;
        };

        match gw_outcome {
            Ok(turn) => {
                *last_ctx_tokens = turn.usage_tokens;

                if ctx.show_thought {
                    if let Some(ref th) = turn.thought {
                        if !th.trim().is_empty() {
                            println!("\n{}  🧠 [Thought] {}{}", DIM, th.trim(), RST);
                        }
                    }
                }

                history.push(json!({
                    "role": "model",
                    "parts": turn.raw_parts
                }));

                if turn.tool_calls.is_empty() {
                    let clean_msg = format_display_message(&turn.text);
                    let display_tok = (*last_ctx_tokens).max(estimate_history_tokens(history));
                    print_formatted_reply(
                        &turn.model,
                        &clean_msg,
                        turn_start.elapsed().as_secs_f64(),
                        display_tok,
                    );
                    if !tools_used.is_empty() {
                        record_evolution(
                            ctx.cwd,
                            "success",
                            "Master",
                            &tools_used.join(" -> "),
                            &format!(
                                "أنجز ({} أدوات): {}",
                                tools_used.len(),
                                raw_user_input.chars().take(100).collect::<String>()
                            ),
                        );
                    }
                    save_project_session(ctx.cwd, history);
                    break;
                }

                if !turn.text.trim().is_empty() {
                    println!(
                        "\n{}💭 [{}]{} {}",
                        DIM,
                        turn.model,
                        RST,
                        format_display_message(&turn.text)
                    );
                }

                let batch_sig: String = turn
                    .tool_calls
                    .iter()
                    .map(|c| format!("{}:{}", c.name, c.args))
                    .collect::<Vec<_>>()
                    .join("|");
                if batch_sig == last_batch_sig {
                    repeat_count += 1;
                } else {
                    last_batch_sig = batch_sig;
                    repeat_count = 1;
                }

                let Some(response_parts) = execute_batch_calls(
                    ctx,
                    &turn.tool_calls,
                    &mut last_printed_steps,
                    &mut tools_used,
                    repeat_count,
                )
                .await
                else {
                    println!(
                        "\n{}⚠ تم إيقاف تنفيذ الأداة بواسطة المستخدم (Ctrl+C).{}",
                        AMBER, RST
                    );
                    ensure_alternating_history(history);
                    save_project_session(ctx.cwd, history);
                    break;
                };

                history.push(json!({
                    "role": "user",
                    "parts": response_parts
                }));
                compact_history_1m(history, effective_context_budget_tokens());
                save_project_session(ctx.cwd, history);
            }
            Err(e) => {
                record_evolution(ctx.cwd, "failure", "Master", "gateway", &format!("{}", e));
                println!("\n{}● خطأ بالبوابة: {}{}", RED, e, RST);
                ensure_alternating_history(history);
                save_project_session(ctx.cwd, history);
                break;
            }
        }
        step += 1;
    }
}

fn show_diff_summary(cwd: &str) {
    let backups = list_project_backups(cwd);
    if backups.is_empty() {
        println!("{}  ⎿ لا توجد تعديلات مسجلة من الوكيل بعد.{}", DIM, RST);
    } else {
        println!("\n{}  آخر التعديلات المسجلة (النسخ الاحتياطية):{}", CYAN, RST);
        for b in backups.iter().rev().take(8) {
            println!("  • [{}] {}", b.action, b.original_path);
        }
        if let Some(diff_txt) = compute_last_backup_diff(cwd) {
            println!("\n{}  فروقات آخر تعديل:{}", CYAN, RST);
            for line in diff_txt.lines() {
                if line.starts_with('+') {
                    println!("  {}{}{}", GREEN, line, RST);
                } else if line.starts_with('-') {
                    println!("  {}{}{}", RED, line, RST);
                } else {
                    println!("  {}{}{}", DIM, line, RST);
                }
            }
        }
    }
    if let Ok(out) = Command::new("git")
        .args(["-C", cwd, "diff", "--color=never"])
        .output()
    {
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            if !txt.trim().is_empty() {
                println!("\n{}  فروقات Git:{}\n", CYAN, RST);
                for line in txt.lines().take(60) {
                    if line.starts_with('+') && !line.starts_with("+++") {
                        println!("  {}{}{}", GREEN, line, RST);
                    } else if line.starts_with('-') && !line.starts_with("---") {
                        println!("  {}{}{}", RED, line, RST);
                    } else {
                        println!("  {}{}{}", DIM, line, RST);
                    }
                }
            }
        }
    }
}

fn resolve_vault_path() -> PathBuf {
    if let Ok(p) = env::var("BOURN_VAULT_PATH") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    bourn_home_dir().join("free_providers.json")
}

fn classify_key_provider(k: &str) -> &'static str {
    if k.contains('|') && !k.contains(' ') {
        "cf_accounts"
    } else if k.starts_with("AIza") {
        "google_keys"
    } else if k.starts_with("sk-free-") {
        "freeai_keys"
    } else if k.starts_with("gsk_") {
        "groq_keys"
    } else if k.starts_with("sk-or-") {
        "openrouter_keys"
    } else if k.starts_with("nvapi-") {
        "nvidia_keys"
    } else if k.starts_with("csk-") {
        "cerebras_keys"
    } else if k.starts_with("hf_") {
        "hf_tokens"
    } else if k.starts_with("ghp_") || k.starts_with("github_pat_") {
        "github_tokens"
    } else {
        "unknown"
    }
}

fn provider_vault_field(prov: &str) -> Option<&'static str> {
    match prov.trim().to_lowercase().as_str() {
        "google" | "gemini" => Some("google_keys"),
        "freeai" | "free.ai" => Some("freeai_keys"),
        "groq" => Some("groq_keys"),
        "openrouter" => Some("openrouter_keys"),
        "nvidia" => Some("nvidia_keys"),
        "cerebras" => Some("cerebras_keys"),
        "sambanova" => Some("sambanova_keys"),
        "mistral" => Some("mistral_keys"),
        "deepseek" => Some("deepseek_keys"),
        "together" => Some("together_keys"),
        "github" | "github_models" => Some("github_tokens"),
        "huggingface" | "hf" => Some("hf_tokens"),
        "cloudflare" | "cf" => Some("cf_accounts"),
        _ => None,
    }
}

fn import_keys_local(provider: &str, file_path: &str) -> Result<String, String> {
    let raw = if file_path == "-" {
        let mut s = String::new();
        io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| format!("فشل قراءة stdin: {}", e))?;
        s
    } else {
        fs::read_to_string(file_path).map_err(|e| format!("تعذر قراءة '{}': {}", file_path, e))?
    };

    let mut keys: Vec<String> = Vec::new();
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw.trim()) {
        for v in arr {
            if let Some(s) = v.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    keys.push(t.to_string());
                }
            }
        }
    } else {
        for part in raw.split(|c| c == '\n' || c == '\r' || c == ',' || c == ';') {
            let t = part.trim().trim_matches('"').trim_matches('\'');
            if !t.is_empty() && !t.starts_with('#') {
                keys.push(t.to_string());
            }
        }
    }
    if keys.is_empty() {
        return Err("لم يُعثر على أي مفاتيح صالحة في الملف.".to_string());
    }

    let vault_path = resolve_vault_path();
    let mut vault: Value = fs::read_to_string(&vault_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));

    let mut added_total = 0usize;
    let mut skipped_unknown = 0usize;
    let is_auto = provider.eq_ignore_ascii_case("auto");

    for k in keys {
        let field = if is_auto {
            let cls = classify_key_provider(&k);
            if cls == "unknown" {
                skipped_unknown += 1;
                continue;
            }
            cls
        } else {
            provider_vault_field(provider).ok_or_else(|| {
                format!(
                    "مزوّد غير معروف '{}'. المدعوم: auto, freeai, google, groq, cerebras, sambanova, openrouter, nvidia, mistral, deepseek, together, github, cloudflare, huggingface",
                    provider
                )
            })?
        };

        if field == "cf_accounts" {
            let mut parts = k.splitn(2, |c| c == '|' || c == ':');
            let acc = parts.next().unwrap_or("").trim();
            let tok = parts.next().unwrap_or("").trim();
            if !acc.is_empty() && !tok.is_empty() {
                let arr = vault["cf_accounts"].as_array().cloned().unwrap_or_default();
                let exists = arr
                    .iter()
                    .any(|x| x["account_id"].as_str() == Some(acc) && x["api_token"].as_str() == Some(tok));
                if !exists {
                    let mut new_arr = arr;
                    new_arr.push(json!({"account_id": acc, "api_token": tok}));
                    vault["cf_accounts"] = Value::Array(new_arr);
                    added_total += 1;
                }
            }
        } else {
            let arr = vault[field].as_array().cloned().unwrap_or_default();
            let exists = arr.iter().any(|x| x.as_str() == Some(k.as_str()));
            if !exists {
                let mut new_arr = arr;
                new_arr.push(Value::String(k));
                vault[field] = Value::Array(new_arr);
                added_total += 1;
            }
        }
    }

    let pretty = serde_json::to_string_pretty(&vault).map_err(|e| e.to_string())?;
    write_atomic(&vault_path, &format!("{}\n", pretty))
        .map_err(|e| format!("فشل كتابة '{}': {}", vault_path.display(), e))?;

    Ok(format!(
        "تم استيراد {} مفتاح جديد بنجاح في {} (تجاهل غير معروف: {}).",
        added_total,
        vault_path.display(),
        skipped_unknown
    ))
}

async fn show_keys_status(client: &Client, api_url: &str) {
    println!("\n{}🔑 حالة حوض المفاتيح (13 مزوّداً):{}", BOLD, CYAN);
    print!("{}", RST);
    let vault_path = resolve_vault_path();
    if let Ok(raw) = fs::read_to_string(&vault_path) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
            let mut total = 0usize;
            for (k, v) in &map {
                let cnt = v.as_array().map(|a| a.len()).unwrap_or(0);
                total += cnt;
                let col = if cnt > 0 { GREEN } else { DIM };
                println!("  {}• {:<16}{} {} مفتاح", col, k, RST, cnt);
            }
            println!("{}  المجموع المحلي في الخزنة: {} مفتاح{}", CYAN, total, RST);
            return;
        }
    }
    match client.get(api_url).send().await {
        Ok(r) => {
            if let Ok(j) = r.json::<Value>().await {
                if let Some(pool) = j.get("pool").and_then(|p| p.as_object()) {
                    for (name, info) in pool {
                        let cnt = info.get("keys").and_then(|x| x.as_u64()).unwrap_or(0);
                        let col = if cnt > 0 { GREEN } else { DIM };
                        println!("  {}• {:<14}{} {} مفتاح", col, name, RST, cnt);
                    }
                    return;
                }
            }
            println!("{}  ⎿ تعذر قراءة تفاصيل الحوض من البوابة.{}", AMBER, RST);
        }
        Err(e) => println!("{}  ⎿ خطأ الاتصال بالبوابة: {}{}", RED, e, RST),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    let opts = match parse_cli_args(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{}خطأ: {}{}", RED, e, RST);
            std::process::exit(2);
        }
    };

    if opts.show_help {
        print_cli_usage();
        return Ok(());
    }
    if opts.show_version {
        println!("bourn {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if opts.mcp_status {
        let cur = opts
            .cwd_override
            .clone()
            .unwrap_or_else(current_cwd);
        let mgr = global_mcp();
        println!("{}", mgr.status_report(&cur).await);
        println!("\n{}", mgr.list_tools_report(&cur, None).await);
        return Ok(());
    }
    if opts.list_skills_only {
        let cur = opts
            .cwd_override
            .clone()
            .unwrap_or_else(current_cwd);
        let skills = list_installed_skills(&cur);
        println!("المهارات المثبتة ({}):", skills.len());
        for (name, p) in skills {
            let desc = extract_skill_description(&p);
            println!("• {} — {} ({})", name, desc, p.display());
        }
        return Ok(());
    }
    if let Some((ref prov, ref fpath)) = opts.import_keys {
        match import_keys_local(prov, fpath) {
            Ok(msg) => {
                println!("{}● {}{}", GREEN, msg, RST);
                return Ok(());
            }
            Err(e) => {
                eprintln!("{}خطأ: {}{}", RED, e, RST);
                std::process::exit(1);
            }
        }
    }

    if let Some(ref new_dir) = opts.cwd_override {
        if let Err(e) = env::set_current_dir(new_dir) {
            eprintln!(
                "{}تعذر الانتقال إلى المجلد '{}': {}{}",
                RED, new_dir, e, RST
            );
            std::process::exit(1);
        }
    }

    let mut cfg = load_config();
    let mut cfg_changed = false;
    if let Some(u) = opts.url_override {
        cfg.api_url = u.trim().to_string();
        cfg_changed = true;
    }
    if let Some(tok) = opts.token_override {
        cfg.server_token = tok;
        cfg_changed = true;
    }
    if let Some(u) = opts.provider_url {
        cfg.provider_url = u.trim().to_string();
        cfg_changed = true;
    }
    if let Some(k) = opts.provider_key {
        cfg.provider_key = k.trim().to_string();
        cfg_changed = true;
    }
    if let Some(m) = opts.provider_model {
        cfg.provider_model = m.trim().to_string();
        cfg_changed = true;
    }
    if cfg_changed {
        if let Err(e) = save_config(&cfg) {
            eprintln!("{}تحذير: تعذر حفظ الإعدادات في config.json: {}{}", AMBER, e, RST);
        } else {
            println!("{}● تم حفظ إعدادات البوابة في ~/.bourn/config.json{}", GREEN, RST);
        }
    }
    let direct_provider = !cfg.provider_url.trim().is_empty() && !cfg.provider_model.trim().is_empty();
    if cfg.api_url.trim().is_empty() && !direct_provider {
        eprintln!(
            "{}خطأ: رابط البوابة غير مهيأ. مرّر --url <URL> أو عيّن BOURN_API_URL أو أضف api_url في ~/.bourn/config.json.{}",
            RED, RST
        );
        std::process::exit(1);
    }
    if cfg.server_token.trim().is_empty() && !direct_provider {
        eprintln!(
            "{}خطأ: توكن البوابة غير مهيأ. مرّر --token <TOKEN> أو عيّن BOURN_API_TOKEN.{}",
            RED, RST
        );
        std::process::exit(1);
    }

    let mut mode = opts
        .mode
        .unwrap_or_else(|| parse_mode_str(&cfg.default_mode));
    let mut model_override = opts.model_override.or(cfg.model.clone());
    let max_steps = opts
        .max_steps
        .unwrap_or(if opts.heavy { 150 } else { cfg.max_steps });
    let exec_timeout = if opts.heavy {
        cfg.execute_timeout_secs.max(420)
    } else {
        cfg.execute_timeout_secs
    };
    let http_timeout = if opts.heavy { 240 } else { 180 };
    let cwd = current_cwd();

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(http_timeout))
        .build()?;

    let mut history: Vec<Value> = if opts.force_new {
        Vec::new()
    } else {
        load_project_session(&cwd)
    };
    if !history.is_empty() {
        refresh_bootstrap_in_history(&mut history, &cwd);
    }
    let mut first_turn = history.is_empty();
    let mut show_thought = false;
    let mut last_ctx_tokens = if history.is_empty() {
        0
    } else {
        estimate_history_tokens(&history)
    };

    let piped_prompt = if opts.one_shot_prompt.is_none() && !io::stdin().is_terminal() {
        let mut buf = String::new();
        let _ = io::stdin().read_to_string(&mut buf);
        let trimmed = buf.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    } else {
        None
    };

    if let Some(single_prompt) = opts.one_shot_prompt.or(piped_prompt) {
        if opts.harness == "freehand" {
            let code = run_freehand_cli(
                &cwd,
                &single_prompt,
                model_override.as_deref(),
                opts.force_new,
                &opts.attachments,
            );
            if code != 0 {
                std::process::exit(code);
            }
            return Ok(());
        }
        let mut tctx = TurnCtx {
            client: &client,
            api_url: &cfg.api_url,
            server_token: &cfg.server_token,
            provider_url: &cfg.provider_url,
            provider_key: &cfg.provider_key,
            provider_model: &cfg.provider_model,
            model_override: &mut model_override,
            cwd: &cwd,
            mode: &mut mode,
            execute_timeout_secs: exec_timeout,
            max_steps,
            auto_continue: opts.auto_continue,
            show_thought,
            interactive: false,
        };
        run_agent_turn(
            &mut tctx,
            &mut history,
            &mut first_turn,
            &mut last_ctx_tokens,
            &single_prompt,
            &opts.attachments,
        )
        .await;
        return Ok(());
    }

    let mut active_harness = opts.harness.clone();
    print_banner(&cwd, mode);
    if active_harness == "freehand" {
        println!(
            "{}  ⎿ المحرك النشط: Microsoft FreeHand (/harness bourn للعودة){}",
            CYAN, RST
        );
    }
    if !history.is_empty() {
        println!(
            "{}  ⎿ استُمرّت جلسة المشروع تلقائياً مع تحديث السياق ({} رسالة • ~{} / 1.0M توكن) — اكتب /new لبدء جلسة جديدة{}",
            GREEN,
            history.len(),
            format_tok_count(last_ctx_tokens),
            RST
        );
    }

    let mut rl = Editor::new()?;
    rl.set_helper(Some(MaqamHelper { cwd: cwd.clone() }));
    let hist_file = bourn_home_dir().join("input_history.txt");
    let _ = rl.load_history(&hist_file);

    let mut tctx = TurnCtx {
        client: &client,
        api_url: &cfg.api_url,
        server_token: &cfg.server_token,
        provider_url: &cfg.provider_url,
        provider_key: &cfg.provider_key,
        provider_model: &cfg.provider_model,
        model_override: &mut model_override,
        cwd: &cwd,
        mode: &mut mode,
        execute_timeout_secs: exec_timeout,
        max_steps,
        auto_continue: opts.auto_continue,
        show_thought,
        interactive: true,
    };

    loop {
        let prompt_str = format!("\n{}{}❯{} ", BOLD, ROSE, RST);
        let line_res = rl.readline(&prompt_str);
        let user_input = match line_res {
            Ok(line) => {
                let t = line.trim().to_string();
                if !t.is_empty() {
                    let _ = rl.add_history_entry(&t);
                }
                t
            }
            Err(ReadlineError::Interrupted) => {
                println!("{}  ⎿ اكتب exit للخروج أو أدخل طلبك.{}", DIM, RST);
                continue;
            }
            Err(ReadlineError::Eof) => break,
            Err(e) => {
                eprintln!("{}خطأ قراءة الإدخال: {}{}", RED, e, RST);
                break;
            }
        };
        if user_input.is_empty() {
            continue;
        }
        if user_input.eq_ignore_ascii_case("exit") || user_input.eq_ignore_ascii_case("quit") {
            if !history.is_empty() {
                save_project_session(&cwd, &history);
            }
            let _ = rl.save_history(&hist_file);
            let (ok, err) = evolution_counts();
            println!(
                "\n{}● حُفظت جلسة المشروع ({}) وأُغلق BOURN{} {}(التعلّم: {}✓ / {}✗) — إلى اللقاء!{}",
                CORAL, cwd, RST, DIM, ok, err, RST
            );
            break;
        }
        if user_input == "/help" {
            print_help();
            continue;
        }
        if user_input == "/keys" {
            show_keys_status(&client, &cfg.api_url).await;
            continue;
        }
        if user_input == "/checkpoint" {
            match load_project_checkpoint(&cwd) {
                Some(cp) => println!("\n{}", cp),
                None => println!("{}  ⎿ لا توجد نقطة استئناف محفوظة لهذا المشروع بعد.{}", DIM, RST),
            }
            continue;
        }
        if user_input == "/debug" {
            show_thought = !show_thought;
            println!(
                "{}  ⎿ عرض التفكير الصامت: {}{}",
                CYAN,
                if show_thought { "مفعّل" } else { "مخفي" },
                RST
            );
            continue;
        }
        if user_input == "/status" {
            let cur_tok = last_ctx_tokens.max(estimate_history_tokens(&history));
            let pct = (cur_tok as f64 / MODEL_MAX_TOKENS as f64) * 100.0;
            println!(
                "\n{}  📊 حالة الذاكرة والسياق:{} {} رسالة | {} / 1.0M توكن ({:.2}%) | النموذج: {}",
                CYAN,
                RST,
                history.len(),
                format_tok_count(cur_tok),
                pct,
                tctx.model_override.as_deref().unwrap_or("تلقائي (سلسلة البوابة)")
            );
            println!("\n{}", load_bootstrap_context(&cwd));
            continue;
        }
        if user_input == "/sessions" {
            let list = list_all_project_sessions();
            if list.is_empty() {
                println!("{}  ⎿ لا توجد جلسات محفوظة بعد.{}", DIM, RST);
            } else {
                println!("\n{}الجلسات المحفوظة ({}):{}", BOLD, list.len(), RST);
                for (_, path, cnt, goal) in list {
                    let g: String = goal.chars().take(55).collect();
                    println!(
                        "  • {} ({} رسالة){}",
                        path,
                        cnt,
                        if g.is_empty() {
                            String::new()
                        } else {
                            format!(" — {}", g)
                        }
                    );
                }
            }
            continue;
        }
        if let Some(p) = user_input.strip_prefix("/export") {
            let msg = export_session_markdown(&cwd, p.trim(), &history);
            println!("{}  ⎿ {}{}", GREEN, msg, RST);
            continue;
        }
        if user_input == "/new" || user_input == "/clear" {
            history.clear();
            clear_project_session(&cwd);
            first_turn = true;
            last_ctx_tokens = 0;
            println!(
                "{}  ⎿ بدأت جلسة جديدة نظيفة مع إبقاء Project Brain والذاكرة الدائمة.{}",
                GREEN, RST
            );
            continue;
        }
        if let Some(m) = user_input.strip_prefix("/mode") {
            match m.trim().to_lowercase().as_str() {
                "supervised" => {
                    *tctx.mode = AutonomyMode::Supervised;
                    println!("{}  ⎿ الوضع الآن: Supervised{}", GREEN, RST);
                }
                "hybrid" => {
                    *tctx.mode = AutonomyMode::Hybrid;
                    println!("{}  ⎿ الوضع الآن: Hybrid{}", GREEN, RST);
                }
                "autonomous" | "auto" => {
                    *tctx.mode = AutonomyMode::Autonomous;
                    println!("{}  ⎿ الوضع الآن: Autonomous{}", GREEN, RST);
                }
                "root" => {
                    *tctx.mode = AutonomyMode::Root;
                    println!("{}  ⎿ {}الوضع الآن: ROOT — open code، كل شيء ينفذ بلا سؤال{}", GREEN, BOLD, RST);
                    println!("{}  ⎿ كل الأدوات مسموحة، الأوامر الحساسة تُنفَّذ مباشرة.{}{}", AMBER, DIM, RST);
                }
                _ => println!(
                    "{}  ⎿ استخدم: /mode hybrid | supervised | autonomous | root{}",
                    AMBER, RST
                ),
            }
            continue;
        }
        if let Some(m) = user_input.strip_prefix("/model") {
            let arg = m.trim();
            if arg.is_empty() {
                println!(
                    "{}  ⎿ النموذج الحالي: {}{}",
                    CYAN,
                    tctx.model_override.as_deref().unwrap_or("تلقائي (سلسلة البوابة)"),
                    RST
                );
            } else if arg.eq_ignore_ascii_case("reset") {
                *tctx.model_override = None;
                println!("{}  ⎿ أُعيد النموذج إلى الوضع التلقائي.{}", GREEN, RST);
            } else {
                *tctx.model_override = Some(arg.to_string());
                println!("{}  ⎿ تم تحديد النموذج: {}{}", GREEN, arg, RST);
            }
            continue;
        }
        if let Some(p) = user_input.strip_prefix("/provider") {
            let parts: Vec<&str> = p.trim().splitn(3, char::is_whitespace).collect();
            match parts.first().copied() {
                None | Some("status") => {
                    let cfgc = load_config();
                    println!("{}╭─ المزود المباشر ─────────────────────{}", CYAN, RST);
                    println!("{}│{} الرابط:  {}", CYAN, RST, if cfgc.provider_url.is_empty() { "(غير مضبوط — وضع البوابة)" } else { &cfgc.provider_url });
                    println!("{}│{} المفتاح: {}", CYAN, RST, if cfgc.provider_key.is_empty() { "(غير مضبوط)" } else { "•••••••• مضبوط" });
                    println!("{}│{} النموذج: {}", CYAN, RST, if cfgc.provider_model.is_empty() { "(غير مضبوط)" } else { &cfgc.provider_model });
                    println!("{}╰─────────────────────────────────────{}", CYAN, RST);
                    println!("{}  الاستخدام: /provider set <url> <key> <model>  أو  /provider clear{}", DIM, RST);
                }
                Some("set") => {
                    if parts.len() < 3 {
                        println!("{}  ⎿ الاستخدام: /provider set <url> <key> <model>{}", AMBER, RST);
                    } else {
                        // url  key  model...
                        let rest = p.trim().strip_prefix("set").unwrap_or("").trim();
                        let mut it = rest.splitn(3, char::is_whitespace);
                        let u = it.next().unwrap_or("");
                        let k = it.next().unwrap_or("");
                        let m = it.next().unwrap_or("");
                        if u.is_empty() || k.is_empty() || m.is_empty() {
                            println!("{}  ⎿ تحتاج ثلاث قيم: رابط + مفتاح + اسم النموذج{}", AMBER, RST);
                        } else {
                            let mut cfgc = load_config();
                            cfgc.provider_url = u.to_string();
                            cfgc.provider_key = k.to_string();
                            cfgc.provider_model = m.to_string();
                            match save_config(&cfgc) {
                                Ok(_) => println!("{}  ⎿ ✓ المزود المباشر محفوظ: {} ← {}{}", GREEN, u, m, RST),
                                Err(e) => println!("{}  ⎿ خطأ حفظ: {}{}", RED, e, RST),
                            }
                        }
                    }
                }
                Some("clear") => {
                    let mut cfgc = load_config();
                    cfgc.provider_url.clear();
                    cfgc.provider_key.clear();
                    cfgc.provider_model.clear();
                    let _ = save_config(&cfgc);
                    println!("{}  ⎿ أُزيل المزود المباشر — عاد وضع البوابة.{}", GREEN, RST);
                }
                _ => println!("{}  ⎿ استخدم: /provider status | set <url> <key> <model> | clear{}", AMBER, RST),
            }
            continue;
        }
        if let Some(p) = user_input.strip_prefix("/insta") {
            let arg = p.trim();
            if arg.is_empty() {
                println!("{}╭─ BOURN × Instagram ─────────────────{}", CYAN, RST);
                println!("{}│{} /insta connect <token> [ig_user_id]", CYAN, RST);
                println!("{}│{} /insta profile", CYAN, RST);
                println!("{}│{} /insta insights [limit]", CYAN, RST);
                println!("{}│{} /insta publish <image_url|video_url> + caption عبر الوكيل", CYAN, RST);
                println!("{}│{} /insta schedule — عن طريق الوكيل مع publish_at", CYAN, RST);
                println!("{}│{} /insta run — تنفيذ الجدولة المستحقة الآن", CYAN, RST);
                println!("{}╰────────────────────────────────────{}", CYAN, RST);
            } else {
                let parts: Vec<&str> = arg.splitn(3, char::is_whitespace).collect();
                let action = parts[0];
                let mut tool_args = serde_json::json!({});
                match action {
                    "connect" => {
                        if parts.len() < 2 {
                            println!("{}  ⎿ الاستخدام: /insta connect <token> [ig_user_id]{}", AMBER, RST);
                            continue;
                        }
                        tool_args["action"] = serde_json::json!("connect");
                        tool_args["token"] = serde_json::json!(parts[1]);
                        if let Some(id) = parts.get(2) {
                            tool_args["ig_user_id"] = serde_json::json!(id);
                        }
                    }
                    "profile" => { tool_args["action"] = serde_json::json!("profile"); }
                    "insights" => {
                        tool_args["action"] = serde_json::json!("insights");
                        if let Some(l) = parts.get(1) {
                            if let Ok(n) = l.parse::<u64>() { tool_args["limit"] = serde_json::json!(n); }
                        }
                    }
                    "run" => { tool_args["action"] = serde_json::json!("scheduler"); }
                    _ => {
                        println!("{}  ⎿ عملية غير معروفة — فاضّ الوكيل مباشرة بأداة insta_manage{}", AMBER, RST);
                        continue;
                    }
                }
                let call = crate::tools::ToolCall {
                    name: "insta_manage".to_string(),
                    args: tool_args,
                };
                let out = crate::tools::execute_tool_call(
                    &client,
                    &cwd,
                    &call,
                    tctx.mode,
                    exec_timeout,
                    true,
                    &mut None,
                )
                .await;
                println!("\n{}", out);
            }
            continue;
        }
        if user_input == "/magic" || user_input.starts_with("/magic ") {
            let arg = user_input.strip_prefix("/magic").unwrap_or("").trim();
            if !arg.is_empty() {
                println!("{}  ⎿ النص المباشر: {}", DIM, arg);
                run_agent_turn(
                    &mut tctx, &mut history, &mut first_turn, &mut last_ctx_tokens, arg, &[],
                )
                .await;
                save_project_session(&cwd, &history);
                continue;
            }
            // تسجيل صوتي من الميكروفون عبر termux-microphone-record أو arecord
            let home = env::var("HOME").unwrap_or_else(|_| ".".into());
            let _ = fs::create_dir_all(format!("{}/.bourn", home));
            let ts = now_epoch();
            let rec_m4a = format!("{}/.bourn/magic_{}.m4a", home, ts);
            let rec_wav = format!("{}/.bourn/magic_{}.wav", home, ts);

            let mut launched: Option<(std::process::Child, String)> = None;
            let mut candidates: Vec<(Vec<String>, String)> = vec![
                (
                    vec!["termux-microphone-record".into(), "-f".into(), rec_m4a.clone(), "-l".into(), "30".into()],
                    rec_m4a.clone(),
                ),
                (
                    vec!["arecord".into(), "-f".into(), "S16_LE".into(), "-r".into(), "16000".into(), "-d".into(), "30".into(), rec_wav.clone()],
                    rec_wav.clone(),
                ),
            ];
            for (spec, out_path) in candidates.drain(..) {
                let mut cmd = Command::new(&spec[0]);
                for a in &spec[1..] { cmd.arg(a); }
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
                match cmd.spawn() {
                    Ok(child) => { launched = Some((child, out_path)); break; }
                    Err(_) => continue,
                }
            }
            let Some((mut child, out_path)) = launched else {
                println!("{}  ⎿ لا يوجد مسجل صوت. ثبّت: pkg install sox  أو  pkg install termux-api{}", AMBER, RST);
                continue;
            };
            println!("{}  ✨ اضغط كلامك الآن... ثم Enter للإرسال (أو انتظر 30 ثانية){}", BOLD, RST);
            let _ = io::stdout().flush();
            let mut stop = String::new();
            let _ = io::stdin().read_line(&mut stop);
            let _ = child.kill();
            let _ = child.wait();

            let recorded = match fs::metadata(&out_path) {
                Ok(m) if m.len() > 1000 => out_path,
                _ => {
                    println!("{}  ⎿ التسجيل فارغ أو فشل — تأكد من إذن الميكروفون{}", AMBER, RST);
                    continue;
                }
            };
            let attachments = vec![recorded.clone()];
            run_agent_turn(
                &mut tctx, &mut history, &mut first_turn, &mut last_ctx_tokens,
                "[magic] اسمع المقطع الصوتي المرفق واستخرج طلبي ونفّذه فوراً — الصوت هو الأمر.",
                &attachments,
            )
            .await;
            let _ = fs::remove_file(&recorded);
            save_project_session(&cwd, &history);
            continue;
        }
        if let Some(q) = user_input.strip_prefix("/memory") {
            println!("\n{}", search_memory(&cwd, q.trim(), 10));
            continue;
        }
        if user_input == "/evolve" {
            println!("\n{}", load_evolution_summary(10));
            continue;
        }
        if let Some(rest) = user_input.strip_prefix("/mcp") {
            let parts: Vec<&str> = rest.trim().split_whitespace().collect();
            let mgr = global_mcp();
            match parts.first().copied().unwrap_or("status") {
                "status" | "list" | "" => {
                    println!("\n{}", mgr.status_report(&cwd).await);
                }
                "tools" => {
                    let srv = parts.get(1).copied();
                    println!("\n{}", mgr.list_tools_report(&cwd, srv).await);
                }
                "enable" => {
                    if let Some(srv) = parts.get(1) {
                        match mgr.enable_server(&cwd, srv, true).await {
                            Ok(m) => println!("{}  ⎿ {}{}", GREEN, m, RST),
                            Err(e) => println!("{}  ⎿ خطأ: {}{}", RED, e, RST),
                        }
                    } else {
                        println!("{}  ⎿ استخدم: /mcp enable <server_name>{}", AMBER, RST);
                    }
                }
                "disable" => {
                    if let Some(srv) = parts.get(1) {
                        match mgr.disable_server(&cwd, srv, true).await {
                            Ok(m) => println!("{}  ⎿ {}{}", GREEN, m, RST),
                            Err(e) => println!("{}  ⎿ خطأ: {}{}", RED, e, RST),
                        }
                    } else {
                        println!("{}  ⎿ استخدم: /mcp disable <server_name>{}", AMBER, RST);
                    }
                }
                "reload" => {
                    mgr.reload_all(&cwd).await;
                    println!("\n{}", mgr.status_report(&cwd).await);
                }
                _ => {
                    println!("{}  ⎿ الأوامر: /mcp [status | tools [srv] | enable <srv> | disable <srv> | reload]{}", AMBER, RST);
                }
            }
            continue;
        }
        if let Some(rest) = user_input.strip_prefix("/skills") {
            let arg = rest.trim();
            if let Some(target) = arg.strip_prefix("show ").map(str::trim) {
                let (_, body) = crate::tools::tool_read_skill(&cwd, target);
                println!("\n{}", body);
                continue;
            }
            let skills = list_installed_skills(&cwd);
            if skills.is_empty() {
                println!(
                    "{}  ⎿ لا توجد مهارات مثبتة في ~/.bourn/skills/{}",
                    DIM, RST
                );
            } else {
                println!("\n{}المهارات المثبتة ({}):{}", BOLD, skills.len(), RST);
                for (name, p) in skills {
                    let desc = extract_skill_description(&p);
                    if desc.is_empty() {
                        println!("  • {} ({})", name, p.display());
                    } else {
                        println!("  • {}{}{} — {} ({})", CYAN, name, RST, desc, p.display());
                    }
                }
            }
            continue;
        }
        if user_input == "/compact" {
            let before = estimate_history_tokens(&history);
            let target = (before / 2).max(2_000);
            let count = compact_history_1m(&mut history, target);
            ensure_alternating_history(&mut history);
            let after = estimate_history_tokens(&history);
            last_ctx_tokens = after;
            save_project_session(&cwd, &history);
            println!(
                "{}  ⎿ ضغط السياق: {} عنصر ({} -> {} توكن){}",
                GREEN,
                count,
                format_tok_count(before),
                format_tok_count(after),
                RST
            );
            continue;
        }
        if user_input == "/diff" {
            show_diff_summary(&cwd);
            continue;
        }
        if user_input == "/undo" {
            println!("{}  ⎿ {}{}", CYAN, undo_last_file_change(&cwd), RST);
            continue;
        }
        if user_input == "/bg" {
            let (_, body) = tool_manage_background(&cwd, "list");
            println!("\n{}", body);
            continue;
        }
        if user_input == "/freehand" {
            active_harness = "freehand".to_string();
            println!(
                "{}  ⎿ تم التحويل إلى محرك Microsoft FreeHand (استخدم /harness bourn للعودة){}",
                GREEN, RST
            );
            continue;
        }
        if let Some(rest) = user_input.strip_prefix("/harness") {
            let arg = rest.trim().to_ascii_lowercase();
            match arg.as_str() {
                "" => {
                    println!("{}  ⎿ المحرك الحالي: {}{}", CYAN, active_harness, RST);
                }
                "bourn" | "freehand" => {
                    active_harness = arg.clone();
                    println!("{}  ⎿ المحرك الآن: {}{}", GREEN, active_harness, RST);
                }
                _ => {
                    println!("{}  ⎿ استخدم: /harness bourn | freehand{}", AMBER, RST);
                }
            }
            continue;
        }

        if active_harness == "freehand" {
            let fh_model: Option<String> = tctx.model_override.clone();
            let _ = run_freehand_cli(
                &cwd,
                &user_input,
                fh_model.as_deref(),
                false,
                &[],
            );
            continue;
        }

        run_agent_turn(
            &mut tctx,
            &mut history,
            &mut first_turn,
            &mut last_ctx_tokens,
            &user_input,
            &[],
        )
        .await;
    }

    let _ = rl.save_history(&hist_file);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_arg_parsing() {
        let args = vec![
            "bourn".to_string(),
            "-y".to_string(),
            "-p".to_string(),
            "check status".to_string(),
            "--max-steps".to_string(),
            "55".to_string(),
            "-m".to_string(),
            "gemini-3.5-flash".to_string(),
            "--attach".to_string(),
            "song.mp3".to_string(),
            "--harness".to_string(),
            "freehand".to_string(),
        ];
        let opts = parse_cli_args(&args).unwrap();
        assert_eq!(opts.mode, Some(AutonomyMode::Autonomous));
        assert_eq!(opts.one_shot_prompt.as_deref(), Some("check status"));
        assert_eq!(opts.max_steps, Some(55));
        assert_eq!(opts.model_override.as_deref(), Some("gemini-3.5-flash"));
        assert_eq!(opts.attachments, vec!["song.mp3".to_string()]);
        assert_eq!(opts.harness, "freehand");
    }

    #[test]
    fn test_prepare_user_media_parts() {
        let ws = format!("/tmp/bourn_mp_{}", crate::memory::now_epoch());
        let _ = fs::create_dir_all(&ws);
        let img = format!("{}/cover.png", ws);
        fs::write(&img, b"\x89PNG\r\n\x1a\n").unwrap();
        let (txt, parts) = prepare_user_prompt_and_media(&ws, "افحص", &[img]);
        assert!(txt.contains("attached_media"));
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["inlineData"]["mimeType"], "image/png");
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn test_at_file_mention_expansion() {
        let ws = format!("/tmp/bourn_at_{}", crate::memory::now_epoch());
        let _ = fs::create_dir_all(&ws);
        let f = format!("{}/notes.txt", ws);
        fs::write(&f, "hello from attached file").unwrap();
        let expanded = expand_at_file_mentions(&ws, "اقرأ @notes.txt ولخصه");
        assert!(expanded.contains("<attached_file"));
        assert!(expanded.contains("hello from attached file"));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn test_key_prefix_classifier() {
        assert_eq!(classify_key_provider("AIzaSyDemoKey123456"), "google_keys");
        assert_eq!(classify_key_provider("sk-free-abc123"), "freeai_keys");
        assert_eq!(classify_key_provider("gsk_demo123"), "groq_keys");
        assert_eq!(classify_key_provider("sk-or-v1-demo"), "openrouter_keys");
        assert_eq!(classify_key_provider("nvapi-demo"), "nvidia_keys");
        assert_eq!(classify_key_provider("csk-demo"), "cerebras_keys");
        assert_eq!(classify_key_provider("hf_demo"), "hf_tokens");
        assert_eq!(classify_key_provider("acc123|tok456"), "cf_accounts");
    }
}
