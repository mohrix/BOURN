use crate::memory::{count_memory_entries, evolution_counts, load_project_session, MODEL_MAX_TOKENS};
use crate::tools::{AutonomyMode, StepItem};

pub const RST: &str = "\x1b[0m";
pub const BOLD: &str = "\x1b[1m";
pub const DIM: &str = "\x1b[38;2;148;163;184m";
pub const ROSE: &str = "\x1b[38;2;225;29;72m";
pub const CORAL: &str = "\x1b[38;2;251;113;133m";
pub const CYAN: &str = "\x1b[38;2;56;189;248m";
pub const GREEN: &str = "\x1b[38;2;52;211;153m";
pub const AMBER: &str = "\x1b[38;2;251;191;36m";
pub const RED: &str = "\x1b[38;2;248;113;113m";
pub const WHITE: &str = "\x1b[38;2;241;245;249m";

pub fn format_tok_count(tok: usize) -> String {
    if tok >= 1_000_000 {
        format!("{:.2}M", tok as f64 / 1_000_000.0)
    } else if tok >= 1_000 {
        format!("{:.1}K", tok as f64 / 1_000.0)
    } else {
        format!("{}", tok)
    }
}

pub fn print_tool_card(tool_title: &str, arg: &str, result_summary: &str, is_err: bool) {
    let dot_col = if is_err { RED } else { CORAL };
    let res_col = if is_err { RED } else { DIM };
    println!(
        "\n{}{}●{} {}{}({}){}",
        BOLD, dot_col, RST, WHITE, tool_title, arg, RST
    );
    println!("  {}⎿  {}{}{}", DIM, res_col, result_summary, RST);
}

pub fn print_steps_checklist(steps: &[StepItem]) {
    if steps.is_empty() {
        return;
    }
    println!(
        "\n{}  ┌─ خطة التنفيذ ({} خطوات) ─────────────────────────{}",
        DIM,
        steps.len(),
        RST
    );
    for s in steps {
        let (icon, col) = match s.status.as_str() {
            "done" => ("✓", GREEN),
            "in_progress" => ("▶", AMBER),
            "failed" => ("✗", RED),
            _ => ("○", DIM),
        };
        println!("{}  │{} {}{}{} {}", DIM, RST, col, icon, RST, s.title);
    }
    println!(
        "{}  └──────────────────────────────────────────────────{}",
        DIM, RST
    );
}

pub fn format_display_message(raw_msg: &str) -> String {
    let trimmed = raw_msg.trim();
    if trimmed.starts_with('{') && trimmed.contains("\"message\"") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(m) = v.get("message").and_then(|x| x.as_str()) {
                return m.replace("\\n", "\n");
            }
        }
    }
    raw_msg.to_string()
}

fn style_inline_tokens(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '`' {
            let mut code = String::new();
            let mut closed = false;
            while let Some(&nc) = chars.peek() {
                chars.next();
                if nc == '`' {
                    closed = true;
                    break;
                }
                code.push(nc);
            }
            if closed {
                out.push_str(CYAN);
                out.push_str(&code);
                out.push_str(RST);
            } else {
                out.push('`');
                out.push_str(&code);
            }
        } else if c == '*' && chars.peek() == Some(&'*') {
            chars.next();
            let mut btxt = String::new();
            let mut closed = false;
            while let Some(nc) = chars.next() {
                if nc == '*' && chars.peek() == Some(&'*') {
                    chars.next();
                    closed = true;
                    break;
                }
                btxt.push(nc);
            }
            if closed {
                out.push_str(BOLD);
                out.push_str(WHITE);
                out.push_str(&btxt);
                out.push_str(RST);
            } else {
                out.push_str("**");
                out.push_str(&btxt);
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn print_formatted_reply(role: &str, msg: &str, elapsed_secs: f64, ctx_tokens: usize) {
    let pct = (ctx_tokens as f64 / MODEL_MAX_TOKENS as f64) * 100.0;
    println!(
        "\n{}{}●{} {}BOURN{} {}[{}]{}  {}⏱ {:.1}s  •  Ctx: {} / 1.0M tok ({:.1}%){}",
        BOLD,
        ROSE,
        RST,
        BOLD,
        WHITE,
        CORAL,
        role,
        RST,
        DIM,
        elapsed_secs,
        format_tok_count(ctx_tokens),
        pct,
        RST
    );

    let mut in_code = false;
    let mut code_lang = String::new();
    for line in msg.lines() {
        let trim = line.trim_start();
        if trim.starts_with("```") {
            let lang = trim.trim_start_matches('`').trim();
            if !in_code {
                in_code = true;
                code_lang = if lang.is_empty() {
                    "code".to_string()
                } else {
                    lang.to_string()
                };
                println!("  {}┌─ {} ───────────────────────────{}", DIM, code_lang, RST);
            } else {
                in_code = false;
                code_lang.clear();
                println!("  {}└───────────────────────────────────{}", DIM, RST);
            }
            continue;
        }
        if in_code {
            let line_col = if code_lang == "diff" {
                if line.starts_with('+') {
                    GREEN
                } else if line.starts_with('-') {
                    RED
                } else {
                    CYAN
                }
            } else {
                CYAN
            };
            println!("  {}│{} {}{}{}", DIM, RST, line_col, line, RST);
            continue;
        }
        if let Some(h) = trim
            .strip_prefix("### ")
            .or_else(|| trim.strip_prefix("## "))
            .or_else(|| trim.strip_prefix("# "))
        {
            println!("  {}{}{}{}", BOLD, CORAL, h, RST);
            continue;
        }
        if let Some(item) = trim.strip_prefix("- ").or_else(|| trim.strip_prefix("* ")) {
            println!("  {}•{} {}", CORAL, RST, style_inline_tokens(item));
            continue;
        }
        if let Some(quote) = trim.strip_prefix("> ") {
            println!("  {}┃{} {}{}{}", CYAN, RST, DIM, style_inline_tokens(quote), RST);
            continue;
        }
        if trim.starts_with('|') && trim.ends_with('|') {
            let is_sep = trim
                .trim_matches('|')
                .chars()
                .all(|c| c == '-' || c == ':' || c == '|' || c == ' ');
            if is_sep {
                println!("  {}{}{}", DIM, trim, RST);
            } else {
                let cells: Vec<String> = trim
                    .trim_matches('|')
                    .split('|')
                    .map(|c| style_inline_tokens(c.trim()))
                    .collect();
                println!("  {}│{} {} {}│{}", DIM, RST, cells.join(&format!(" {}│{} ", DIM, RST)), DIM, RST);
            }
            continue;
        }
        println!("  {}", style_inline_tokens(line));
    }
}

fn pad_box_row(rendered: &str, visible_len: usize, inner_w: usize) -> String {
    let pad = inner_w.saturating_sub(visible_len);
    format!("{}│{} {}{}{}│{}", ROSE, RST, rendered, " ".repeat(pad), ROSE, RST)
}

pub fn print_banner(cwd: &str, mode: AutonomyMode) {
    let mem_cnt = count_memory_entries(cwd);
    let (evo_ok, evo_err) = evolution_counts();
    let saved_msgs = load_project_session(cwd).len();
    let inner_w = 66usize;

    let r1_plain = " ▄▄▄▄▄▄▄   BOURN v1.1 — Autonomous AI Agent";
    let r1 = format!(
        " {}{}▄▄▄▄▄▄▄{}   {}BOURN{} {}v1.1 — Autonomous AI Agent{}",
        BOLD, ROSE, RST, BOLD, WHITE, CORAL, RST
    );

    let r2_plain = " ██▀    ▀█   Code • Web • Instagram • Magic Voice ✨";
    let r2 = format!(
        " {}{}██▀    ▀█{}   {}Code • Web • Instagram • Magic Voice ✨{}",
        BOLD, CORAL, RST, DIM, RST
    );

    let r3_plain = format!(" ██    ▄█   Mode: {} • Budget: 900K / 1.0M tok", mode.label());
    let r3 = format!(
        " {}{}██    ▄█{}   {}Mode:{} {}{}{} • {}Budget:{} {}900K / 1.0M tok{}",
        BOLD, CORAL, RST, DIM, RST, GREEN, mode.label(), RST, DIM, RST, CYAN, RST
    );

    let r4_plain = format!(
        " ▀▀▀▀▀▀▀   Mem: {} saved • Session: {} msgs • Evo: {}✓/{}✗",
        mem_cnt, saved_msgs, evo_ok, evo_err
    );
    let r4 = format!(
        " {}{}▀▀▀▀▀▀▀{}   {}Mem:{} {} saved • {}Session:{} {} msgs • {}Evo:{} {}{}✓{}/{}{}✗{}",
        BOLD, ROSE, RST, DIM, RST, mem_cnt, DIM, RST, saved_msgs, DIM, RST, GREEN, evo_ok, RST, AMBER, evo_err, RST
    );

    println!();
    println!("{}╭{}╮{}", ROSE, "─".repeat(inner_w + 1), RST);
    println!("{}", pad_box_row(&r1, r1_plain.chars().count(), inner_w));
    println!("{}", pad_box_row(&r2, r2_plain.chars().count(), inner_w));
    println!("{}", pad_box_row(&r3, r3_plain.chars().count(), inner_w));
    println!("{}", pad_box_row(&r4, r4_plain.chars().count(), inner_w));
    println!("{}╰{}╯{}", ROSE, "─".repeat(inner_w + 1), RST);
    println!("{}  Project: {}{}", DIM, cwd, RST);
    println!(
        "{}  الأوامر: /help • /mcp • /skills • /keys • /checkpoint • /diff • /undo • /bg • /model • exit{}",
        DIM, RST
    );
}

pub fn print_help() {
    println!("\n{}{}أوامر BOURN v1.1 التفاعلية:{}", BOLD, CORAL, RST);
    println!("  {}/status{}             — عرض حالة الذاكرة (1M)، عقل المشروع، والخدمات الحية", CYAN, RST);
    println!("  {}/keys{}               — عرض حالة حوض المفاتيح الـ 13 مزوّداً بالبوابة", CYAN, RST);
    println!("  {}/checkpoint{}         — عرض آخر نقطة استئناف محفوظة (PROJECT_STATE.md)", CYAN, RST);
    println!("  {}/new{} أو {}/clear{}      — بدء محادثة جديدة لهذا المشروع مع بقاء Project Brain والذاكرة", CYAN, RST, CYAN, RST);
    println!("  {}/sessions{}           — عرض جميع جلسات المشاريع المحفوظة", CYAN, RST);
    println!("  {}/export [ملف.md]{}    — تصدير المحادثة الحالية إلى ملف Markdown", CYAN, RST);
    println!("  {}/mode <type>{}        — التبديل بين hybrid | supervised | autonomous", CYAN, RST);
    println!("  {}/harness [name]{}     — التبديل بين محرك BOURN ومحرك freehand (Microsoft FreeHand)", CYAN, RST);
    println!("  {}/model [اسم|reset]{}  — عرض أو تغيير النموذج المستخدم خلال الجلسة", CYAN, RST);
    println!("  {}/memory [كلمة]{}      — استعراض/بحث الذاكرة الدائمة L1–L5", CYAN, RST);
    println!("  {}/mcp [أمر]{}          — إدارة خوادم MCP (status | enable | disable | tools | reload)", CYAN, RST);
    println!("  {}/skills [show اسم]{}  — عرض أو قراءة المهارات المثبتة", CYAN, RST);
    println!("  {}/diff{}               — عرض الفروقات التفصيلية في Git أو آخر نسخة احتياطية", CYAN, RST);
    println!("  {}/undo{}               — التراجع عن آخر تعديل أو إنشاء/حذف ملف في المشروع", CYAN, RST);
    println!("  {}/bg{}                 — عرض حالة العمليات الخلفية المسجلة", CYAN, RST);
    println!("  {}/compact{}            — ضغط السياق يدوياً وتلخيص الرسائل القديمة", CYAN, RST);
    println!("  {}/evolve{}             — تقرير التعلّم الذاتي والنجاح/الأخطاء", CYAN, RST);
    println!("  {}/debug{}              — إظهار/إخفاء التفكير الصامت للوكيل أثناء العمل", CYAN, RST);
    println!("  {}@مسار_ملف{}          — إرفاق محتوى ملف مباشرة ضمن رسالتك (يدعم Tab للإكمال)", CYAN, RST);
    println!("  {}Ctrl+C{}              — إيقاف الخطوة الحالية بأمان دون فقدان الجلسة", CYAN, RST);
    println!("  {}exit / quit{}         — حفظ الجلسة وتاريخ الإدخال والخروج", CYAN, RST);
}

pub fn print_cli_usage() {
    println!("BOURN v1.1 — وكيل المهام الثقيلة والأنظمة في Rust (13-Provider Pool)");
    println!("\nالاستخدام:");
    println!("  bourn [خيارات]");
    println!("\nالخيارات:");
    println!("  -p, --prompt <TEXT>             تنفيذ مهمة واحدة والخروج (وضع غير تفاعلي)");
    println!("      --harness <NAME>            اختيار المحرك: bourn (افتراضي) أو freehand");
    println!("      --freehand                  تشغيل المهمة عبر محرك Microsoft FreeHand");
    println!("      --attach <FILE>             إرفاق صورة أو صوت/موسيقى أو فيديو أو PDF مع الطلب (قابل للتكرار)");
    println!("      --heavy                     وضع المهام الثقيلة (150 خطوة، مهلة 420s، متابعة تلقائية)");
    println!("      --auto-continue             متابعة تلقائية عند بلوغ حد الخطوات (حتى 300 خطوة)");
    println!("  -n, --new                       بدء جلسة جديدة للمجلد الحالي");
    println!("  -C, --cwd <DIR>                 تحديد مجلد العمل المستهدف");
    println!("  -m, --model <MODEL>             تحديد النموذج (يدعم groq:model أو freeai:qwen-coder...)");
    println!("  -y, --auto-approve              تشغيل بالوضع الذاتي (Autonomous)");
    println!("      --supervised                تشغيل بوضع الموافقة لكل أداة");
    println!("      --hybrid                    الوضع المتوازن (افتراضي)");
    println!("      --max-steps <N>             الحد الأقصى للخطوات في الدورة الواحدة (افتراضي: 80)");
    println!("      --import-keys <PROV> <FILE> استيراد 100+ مفتاح لخزنة البوابة (استخدم auto للتصنيف التلقائي)");
    println!("      --url <URL>                 حفظ واستخدام رابط البوابة في ~/.bourn/config.json");
    println!("      --token <TOKEN>             حفظ واستخدام توكن البوابة في ~/.bourn/config.json");
    println!("  -V, --version                   عرض رقم الإصدار");
    println!("      --mcp-status                اختبار وعرض حالة خوادم وأدوات MCP المتصلة");
    println!("      --skills                    عرض قائمة المهارات المثبتة مع أوصافها");
    println!("  -h, --help                      عرض هذه المساعدة");
}
