//! BOURN v1.1 — وحدة إنستغرام
//! ------------------------------------------------------------------
//! insta_manage : أداة واحدة بكل عمليات إنستغرام عبر Meta Graph API:
//!   connect    — ربط الحساب (access token + ig user id)
//!   profile    — بروفايل الحساب ومؤشراته
//!   insights   — تحليل آخر المنشورات (وصول/تفاعل/أفضل توقيت)
//!   publish    — نشر صورة أو فيديو (container → publish)
//!   schedule   — جدولة منشور لوقت مستقبلي
//!   scheduler  — تنفيذ المنشورات المستحقة الآن
//!   list       — قائمة المنشورات المجدولة
//!
//! الاعتماد: توكن المستخدم مع صلاحيات instagram_basic /
//! instagram_content_publish / pages_read_engagement.
//! بيانات الربط تُحفظ في ~/.bourn/instagram.json بلا تشفير مقابل محلي.

use crate::memory::{bourn_home_dir, now_epoch, write_atomic};
use serde_json::{json, Value};
use std::fs;

const GRAPH: &str = "https://graph.facebook.com/v21.0";

#[derive(Debug, Clone)]
struct InstaCfg {
    token: String,
    ig_user_id: String,
}

fn load_insta_cfg() -> InstaCfg {
    let p = bourn_home_dir().join("instagram.json");
    let v: Value = fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    InstaCfg {
        token: v
            .get("access_token")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string(),
        ig_user_id: v
            .get("ig_user_id")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string(),
    }
}

fn save_insta_cfg(token: &str, ig_user_id: &str) -> Result<(), String> {
    let body = json!({
        "access_token": token,
        "ig_user_id": ig_user_id,
        "connected_at": now_epoch(),
    });
    write_atomic(&bourn_home_dir().join("instagram.json"), &body.to_string())
        .map_err(|e| format!("تعذر حفظ إعدادات إنستغرام: {}", e))
}

fn schedule_path() -> std::path::PathBuf {
    bourn_home_dir().join("instagram_schedule.json")
}

fn load_schedule() -> Vec<Value> {
    fs::read_to_string(schedule_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| Vec::new())
}

fn save_schedule(items: &[Value]) -> Result<(), String> {
    let body = serde_json::to_string_pretty(items).unwrap_or_else(|_| "[]".into());
    write_atomic(&schedule_path(), &body).map_err(|e| format!("تعذر حفظ الجدولة: {}", e))
}

async fn graph_get(client: &reqwest::Client, path: &str, params: &[(&str, &str)]) -> String {
    let url = format!("{}{}", GRAPH, path);
    match client.get(&url).query(params).send().await {
        Ok(r) => {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            if status.is_success() {
                body
            } else {
                format!("فشل Graph API (HTTP {}): {}", status, body)
            }
        }
        Err(e) => format!("فشل الاتصال بـ Graph API: {}", e),
    }
}

async fn graph_post(client: &reqwest::Client, path: &str, form: &[(&str, &str)]) -> String {
    let url = format!("{}{}", GRAPH, path);
    match client.post(&url).form(form).send().await {
        Ok(r) => {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            if status.is_success() {
                body
            } else {
                format!("فشل Graph API (HTTP {}): {}", status, body)
            }
        }
        Err(e) => format!("فشل الاتصال بـ Graph API: {}", e),
    }
}

fn ok(v: &str) -> bool {
    !(v.starts_with("فشل") || v.starts_with("تعذر"))
}

/// المدخل الرئيسي للأداة — يُستدعى من tools.rs
pub async fn execute(
    client: &reqwest::Client,
    cwd: &str,
    action: &str,
    args: &Value,
) -> String {
    let _ = cwd;
    let g = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let cfg = load_insta_cfg();

    match action {
        "connect" => {
            let token = g("token");
            if token.is_empty() {
                return "مرّر توكن الوصول: {\"action\":\"connect\",\"token\":\"EAAG...\"}. \
                        احصل عليه من developers.facebook.com بصلاحيات instagram_basic \
                        و instagram_content_publish و pages_read_engagement."
                    .into();
            }
            // اكتشاف ig_user_id تلقائياً إذا لم يُمرَّر
            let ig_id = if g("ig_user_id").is_empty() {
                let accs = graph_get(
                    client,
                    "/me/accounts",
                    &[("access_token", token.as_str()), ("fields", "id,name,instagram_business_account")],
                )
                .await;
                if !ok(&accs) {
                    return format!("تعذر التحقق من التوكن: {}", accs);
                }
                let v: Value = serde_json::from_str(&accs).unwrap_or_else(|_| json!({}));
                let found = v
                    .get("data")
                    .and_then(|d| d.as_array())
                    .and_then(|pages| {
                        pages
                            .iter()
                            .filter_map(|p| p.get("instagram_business_account"))
                            .filter_map(|iga| iga.get("id"))
                            .filter_map(|i| i.as_str())
                            .next()
                    });
                match found {
                    Some(id) => id.to_string(),
                    None => {
                        return "لا يوجد حساب إنستغرام تجاري مرتبط بصفحة فيسبوك لهذا التوكن. \
                                حوّل الحساب إلى Business واربطه بصفحة ثم أعد المحاولة."
                            .into()
                    }
                }
            } else {
                g("ig_user_id")
            };
            // تحقق نهائي: منberg الحساب يعمل
            let check = graph_get(
                client,
                &format!("/{}", ig_id),
                &[("access_token", token.as_str()), ("fields", "username,followers_count,media_count")],
            )
            .await;
            if !ok(&check) {
                return format!("التوكن مقبول لكن الوصول للحساب فشل: {}", check);
            }
            let v: Value = serde_json::from_str(&check).unwrap_or_else(|_| json!({}));
            let username = v.get("username").and_then(|u| u.as_str()).unwrap_or("?");
            match save_insta_cfg(&token, &ig_id) {
                Ok(_) => format!(
                    "✓ BOURN متصل بحساب @{} (id: {}).\n{}",
                    username,
                    ig_id,
                    serde_json::to_string_pretty(&v).unwrap_or_default()
                ),
                Err(e) => e,
            }
        }

        "profile" => {
            if cfg.token.is_empty() {
                return "الحساب غير مربوط. استخدم connect أولاً.".into();
            }
            graph_get(
                client,
                &format!("/{}", cfg.ig_user_id),
                &[
                    ("access_token", cfg.token.as_str()),
                    ("fields", "username,name,followers_count,follows_count,media_count,profile_picture_url"),
                ],
            )
            .await
        }

        "insights" => {
            if cfg.token.is_empty() {
                return "الحساب غير مربوط. استخدم connect أولاً.".into();
            }
            let limit = args.get("limit").and_then(|l| l.as_u64()).unwrap_or(12);
            let media = graph_get(
                client,
                &format!("/{}/media", cfg.ig_user_id),
                &[
                    ("access_token", cfg.token.as_str()),
                    ("fields", "id,timestamp,media_type,like_count,comments_count,caption"),
                    ("limit", &limit.to_string()),
                ],
            )
            .await;
            if !ok(&media) {
                return media;
            }
            let v: Value = serde_json::from_str(&media).unwrap_or_else(|_| json!({}));
            let mut rows = Vec::new();
            let mut total_likes: u64 = 0;
            let mut total_comments: u64 = 0;
            let mut count: u64 = 0;
            if let Some(items) = v.get("data").and_then(|d| d.as_array()) {
                for m in items {
                    let id = m.get("id").and_then(|i| i.as_str()).unwrap_or("");
                    let ts = m.get("timestamp").and_then(|t| t.as_str()).unwrap_or("");
                    let likes = m.get("like_count").and_then(|l| l.as_u64()).unwrap_or(0);
                    let comments = m.get("comments_count").and_then(|c| c.as_u64()).unwrap_or(0);
                    let mtype = m.get("media_type").and_then(|t| t.as_str()).unwrap_or("?");
                    let caption = m
                        .get("caption")
                        .and_then(|c| c.as_str())
                        .unwrap_or("")
                        .chars()
                        .take(50)
                        .collect::<String>();
                    total_likes += likes;
                    total_comments += comments;
                    count += 1;
                    rows.push(json!({
                        "id": id, "time": ts, "type": mtype,
                        "likes": likes, "comments": comments,
                        "engagement": likes + comments,
                        "caption": caption
                    }));
                }
            }
            let avg_eng = if count > 0 { (total_likes + total_comments) / count } else { 0 };
            json!({
                "summary": {
                    "posts_analyzed": count,
                    "total_likes": total_likes,
                    "total_comments": total_comments,
                    "avg_engagement": avg_eng,
                    "best_format_hint": "قارن engagement حسب type في الصفوف"
                },
                "posts": rows
            })
            .to_string()
        }

        "publish" => {
            if cfg.token.is_empty() {
                return "الحساب غير مربوط. استخدم connect أولاً.".into();
            }
            let image_url = g("image_url");
            let video_url = g("video_url");
            let caption = g("caption");
            if image_url.is_empty() && video_url.is_empty() {
                return "مرّر image_url أو video_url (رابط مباشر عام) + caption.".into();
            }
            // 1) إنشاء الحاوية
            let container = if !image_url.is_empty() {
                graph_post(
                    client,
                    &format!("/{}/media", cfg.ig_user_id),
                    &[
                        ("access_token", cfg.token.as_str()),
                        ("image_url", image_url.as_str()),
                        ("caption", caption.as_str()),
                    ],
                )
                .await
            } else {
                graph_post(
                    client,
                    &format!("/{}/media", cfg.ig_user_id),
                    &[
                        ("access_token", cfg.token.as_str()),
                        ("media_type", "REELS"),
                        ("video_url", video_url.as_str()),
                        ("caption", caption.as_str()),
                    ],
                )
                .await
            };
            if !ok(&container) {
                return format!("فشل إنشاء الحاوية: {}", container);
            }
            let cv: Value = serde_json::from_str(&container).unwrap_or_else(|_| json!({}));
            let creation_id = cv.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
            if creation_id.is_empty() {
                return format!("لم يُعد Graph معرف الحاوية: {}", container);
            }
            // 2) فيديو: انتظار جهوزية المعالجة
            if !video_url.is_empty() {
                let mut ready = false;
                for _ in 0..30 {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    let st = graph_get(
                        client,
                        &format!("/{}", creation_id),
                        &[("access_token", cfg.token.as_str()), ("fields", "status_code")],
                    )
                    .await;
                    let sv: Value = serde_json::from_str(&st).unwrap_or_else(|_| json!({}));
                    match sv.get("status_code").and_then(|s| s.as_str()) {
                        Some("FINISHED") => { ready = true; break; }
                        Some("ERROR") => return format!("فشلت معالجة الفيديو: {}", st),
                        _ => continue,
                    }
                }
                if !ready {
                    return "انتهت مهلة انتظار معالجة الفيديو (90 ثانية) — جرّب النشر لاحقاً بـ publish_container مع id الحاوية.".into();
                }
            }
            // 3) النشر
            let publish = graph_post(
                client,
                &format!("/{}/media_publish", cfg.ig_user_id),
                &[
                    ("access_token", cfg.token.as_str()),
                    ("creation_id", creation_id.as_str()),
                ],
            )
            .await;
            if ok(&publish) {
                format!("✓ نُشر بنجاح: {}", publish)
            } else {
                format!("فشل النشر النهائي: {}", publish)
            }
        }

        "publish_container" => {
            if cfg.token.is_empty() {
                return "الحساب غير مربوط. استخدم connect أولاً.".into();
            }
            let creation_id = g("creation_id");
            if creation_id.is_empty() {
                return "مرّر creation_id".into();
            }
            graph_post(
                client,
                &format!("/{}/media_publish", cfg.ig_user_id),
                &[
                    ("access_token", cfg.token.as_str()),
                    ("creation_id", creation_id.as_str()),
                ],
            )
            .await
        }

        "schedule" => {
            let image_url = g("image_url");
            let video_url = g("video_url");
            let caption = g("caption");
            let when = args.get("publish_at").and_then(|w| w.as_u64()).unwrap_or(0);
            if (image_url.is_empty() && video_url.is_empty()) || caption.is_empty() || when == 0 {
                return "مرّر image_url/video_url + caption + publish_at (epoch ثوانٍ).".into();
            }
            let mut items = load_schedule();
            let id = format!("sch_{}", now_epoch());
            items.push(json!({
                "id": id,
                "image_url": image_url,
                "video_url": video_url,
                "caption": caption,
                "publish_at": when,
                "status": "pending",
                "created_at": now_epoch()
            }));
            match save_schedule(&items) {
                Ok(_) => format!("✓ جُدول المنشور '{}' للنشر عند epoch {} ({} منشور في قائمة الانتظار)", id, when, items.len()),
                Err(e) => e,
            }
        }

        "list" => {
            let items = load_schedule();
            serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into())
        }

        "scheduler" => {
            // ينفذ كل المنشورات المستحقة الآن — تُستدعى دورياً أو يدوياً
            let now = now_epoch();
            let items = load_schedule();
            let mut due: Vec<Value> = Vec::new();
            let mut rest: Vec<Value> = Vec::new();
            let mut results = Vec::new();
            for it in items {
                let when = it.get("publish_at").and_then(|w| w.as_u64()).unwrap_or(u64::MAX);
                let status = it.get("status").and_then(|s| s.as_str()).unwrap_or("");
                if when <= now && status == "pending" {
                    due.push(it);
                } else {
                    rest.push(it);
                }
            }
            for d in due {
                let mut call_args = json!({
                    "caption": d.get("caption").and_then(|c| c.as_str()).unwrap_or(""),
                });
                if let Some(iu) = d.get("image_url").and_then(|i| i.as_str()).filter(|s| !s.is_empty()) {
                    call_args["image_url"] = json!(iu);
                } else if let Some(vu) = d.get("video_url").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    call_args["video_url"] = json!(vu);
                }
                let out = Box::pin(execute(client, cwd, "publish", &call_args)).await;
                let success = out.contains("✓");
                results.push(json!({
                    "id": d.get("id").and_then(|i| i.as_str()).unwrap_or(""),
                    "success": success,
                    "result": out.chars().take(200).collect::<String>()
                }));
                if !success {
                    // أبقه في القائمة كفاشل للاعادة المحاولة اليدوية
                    let mut d2 = d.clone();
                    d2["status"] = json!("failed");
                    rest.push(d2);
                }
            }
            let _ = save_schedule(&rest);
            json!({ "executed": results.len(), "remaining": rest.len(), "results": results })
                .to_string()
        }

        _ => format!(
            "عملية إنستغرام غير معروفة '{}'. المتاح: connect | profile | insights | publish | publish_container | schedule | list | scheduler",
            action
        ),
    }
}

pub fn is_read_only(action: &str) -> bool {
    matches!(action, "profile" | "insights" | "list")
}

pub fn summary(action: &str, args: &Value) -> String {
    let g = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    match action {
        "connect" => {
            let ig = g("ig_user_id");
            let label = if ig.is_empty() { "(auto-detect)".to_string() } else { ig };
            format!("connect {}", label)
        }
        "publish" => format!("publish {}", if !g("image_url").is_empty() { "image" } else { "video" }),
        "schedule" => format!("schedule @{}", g("publish_at")),
        _ => action.to_string(),
    }
}
