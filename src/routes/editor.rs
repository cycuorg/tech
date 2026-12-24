//! EditA、單頁儲存、檔案選擇

use axum::{
    extract::{Form, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use std::fs;
use regex::Regex;

use crate::auth::{self, is_admin};
use crate::content::{
    atomic_write, content_hash, encode_url, escape_html, file_get_contents, list_files,
    load_pages, lock_content, normalize_preformatted_html, parse_pages,
};
use crate::templates::{render_edit_prev_next, render_editor_page, render_simple_message};
use crate::AppState;

#[derive(Deserialize)]
pub struct EditAllQuery {
    saved: Option<String>,
}

fn require_admin(headers: &HeaderMap) -> Result<(), Redirect> {
    if is_admin(headers) {
        Ok(())
    } else {
        Err(Redirect::to("/login"))
    }
}

fn write_content_htm(path: &std::path::Path, data: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir {}: {}", parent.display(), e))?;
    }
    // 備份
    if path.exists() {
        let bak = path.with_extension("htm.bak");
        fs::copy(path, &bak).map_err(|e| format!("backup failed: {}", e))?;
    }
    atomic_write(path, data.as_bytes())
        .map_err(|e| format!("write {} failed: {}", path.display(), e))?;
    // 驗證
    let written = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    eprintln!(
        "[cms-rust] SAVED {} bytes -> {} (verify_meta={})",
        data.len(),
        path.display(),
        written
    );
    if written == 0 && !data.is_empty() {
        return Err("write reported ok but file size is 0".into());
    }
    Ok(())
}

/// 單頁編輯時，無論 TinyMCE 是否保留 attribute，都強制保留該頁原有的永久 ID。
fn preserve_heading_id(html: &str, id: &str) -> String {
    if id.is_empty() { return html.to_string(); }
    let heading_re = Regex::new(r"(?is)<h([1-3])\b([^>]*)>").expect("heading regex");
    let id_re = Regex::new(r#"(?i)(^|\s)id\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)"#).expect("id regex");
    if let Some(found) = heading_re.find(html) {
        let tag = found.as_str();
        if let Some(caps) = heading_re.captures(tag) {
            let attrs = caps.get(2).map(|m| m.as_str()).unwrap_or_default();
            let attrs = if id_re.is_match(attrs) {
                id_re.replace(attrs, format!("${{1}}id=\"{}\"", id).as_str()).into_owned()
            } else {
                format!("{} id=\"{}\"", attrs, id)
            };
            let replacement = format!("<h{}{}>", &caps[1], attrs);
            return format!("{}{}{}", &html[..found.start()], replacement, &html[found.end()..]);
        }
    }
    html.to_string()
}

pub async fn edit_all(
    State(state): State<AppState>,
    Query(q): Query<EditAllQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(r) = require_admin(&headers) {
        return r.into_response();
    }
    let site_title = auth::load_sitetitle(&state.base_dir);
    // 先 load_pages（可能會正規化並寫回），再讀取內容，雜湊值才會一致
    let pages = load_pages(&state.content_path).unwrap_or_default();
    let content = file_get_contents(&state.content_path).unwrap_or_default();
    let base_hash = content_hash(&content);
    // 進入 Edit All 前先修復 pre 內舊 <br>，避免再寫回一行
    let content = normalize_preformatted_html(&content);
    // Edit All 也提供前後頁導覽（以第 0 頁為基準，可進入各單頁 Edit）
    let edit_nav = if pages.is_empty() {
        String::new()
    } else {
        render_edit_prev_next(0, &pages)
    };
    let saved_banner = if q.saved.as_deref() == Some("1") {
        r#"<div class="notice" style="display:block">已成功儲存至 config/content.htm</div>"#
    } else {
        ""
    };
    let editor_html = format!(
        r#"{banner}<h2>Edit All（content.htm）</h2>
<p style="color:#c00">儲存將覆蓋整個 content.htm</p>
<p style="color:#666;font-size:0.9em">路徑：{path}</p>
{edit_nav}
<form id="cms-edit-form" action="/save_page" method="post" accept-charset="UTF-8">
<input type="hidden" name="base_hash" value="{base_hash}">
<textarea class="cms-editor" name="content">{content}</textarea>
</form>
<p style="margin-top:10px">
<button type="button" class="btn cms-save-outside" disabled style="opacity:.5;cursor:not-allowed" onclick="cmsDoSave()">Save All</button>
</p>
{edit_nav}"#,
        banner = saved_banner,
        path = escape_html(&state.content_path.display().to_string()),
        edit_nav = edit_nav,
        content = escape_html(&content),
        base_hash = base_hash,
    );
    let cur = pages.first().map(|p| p.title.as_str()).unwrap_or("");
    Html(render_editor_page(
        &site_title,
        &pages,
        cur,
        &editor_html,
        &state.ip,
        state.port,
    ))
    .into_response()
}

#[derive(Deserialize, Debug)]
pub struct SaveSingleForm {
    page_content: String,
    #[serde(default)]
    page_order: usize,
    #[serde(default)]
    page_hash: String,
    #[allow(dead_code)]
    action: Option<String>,
}

pub async fn save_single_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<SaveSingleForm>,
) -> Response {
    eprintln!(
        "[cms-rust] save_single_page order={} content_len={} path={}",
        form.page_order,
        form.page_content.len(),
        state.content_path.display()
    );

    if !is_admin(&headers) {
        eprintln!("[cms-rust] not admin");
        return Redirect::to("/login").into_response();
    }

    // 先讓 load_pages 完成必要的正規化，再上鎖做讀取→比對→寫入
    let _ = load_pages(&state.content_path);
    let _guard = lock_content();
    let source = file_get_contents(&state.content_path);
    let parsed = source.and_then(|s| parse_pages(&s).map(|p| (s, p)));
    let (source, pages) = match parsed {
        Ok(p) => p,
        Err(e) => {
            return Html(render_simple_message(
                &auth::load_sitetitle(&state.base_dir),
                "讀取失敗",
                &e.to_string(),
            ))
            .into_response();
        }
    };

    if form.page_order >= pages.len() {
        return Html(render_simple_message(
            &auth::load_sitetitle(&state.base_dir),
            "錯誤",
            &format!(
                "page_order {} 超出範圍（共 {} 頁）",
                form.page_order,
                pages.len()
            ),
        ))
        .into_response();
    }

    if form.page_content.trim().is_empty() {
        return Html(render_simple_message(
            &auth::load_sitetitle(&state.base_dir),
            "錯誤",
            "page_content 是空的（TinyMCE 可能沒有把內容寫回 textarea）",
        ))
        .into_response();
    }

    let page = &pages[form.page_order];
    let section_end = page.start + page.heading.len() + page.body.len();
    if content_hash(&source[page.start..section_end]) != form.page_hash {
        return Html(render_simple_message(
            &auth::load_sitetitle(&state.base_dir),
            "未存檔",
            &format!(
                "此頁在您編輯期間已被修改或移動。請複製下方內容，重新開啟該頁後再合併。\n\n{}",
                form.page_content
            ),
        ))
        .into_response();
    }

    // 與 Python ssavePage() action=="save" 一致：寫入 TinyMCE HTML。
    // 額外：pre 內 <br>/CR → LF（SH 需要真正換行；\r 會被 SH 換成空白）。
    let chunk = form
        .page_content
        .replace("// <![CDATA[", "")
        .replace("// ]]>", "");
    let chunk = normalize_preformatted_html(&chunk);
    let mut chunk = preserve_heading_id(&chunk, &page.id);
    if !chunk.ends_with('\n') {
        chunk.push('\n');
    }

    // 只替換本頁區段；第一個標題之前的內容及其他頁面原封不動
    let new_content = format!(
        "{}{}{}",
        &source[..page.start],
        chunk,
        &source[section_end..]
    );

    if parse_pages(&new_content).is_err() {
        return Html(render_simple_message(
            &auth::load_sitetitle(&state.base_dir),
            "未存檔",
            "整份內容至少需要一個非空白的 h1、h2 或 h3 標題。",
        ))
        .into_response();
    }

    match write_content_htm(&state.content_path, &new_content) {
        Ok(()) => {
            drop(_guard);
            // 標題可能已改名，需以存檔後的內容決定導向位置
            let loc = load_pages(&state.content_path)
                .ok()
                .and_then(|p| {
                    p.get(form.page_order)
                        .map(|p| format!("/get_page/{}/1?saved=1", encode_url(&p.title)))
                })
                .unwrap_or_else(|| "/edit_all?saved=1".to_string());
            // Location 必須是合法 Header 值；encode_url 已將中文及控制字元
            // 百分比編碼。即使未來有其他異常，也不可讓 Tokio worker 因 unwrap panic。
            match Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, loc)
                .body(axum::body::Body::empty())
            {
                Ok(response) => response,
                Err(error) => {
                    eprintln!("[cms-rust] failed to build editor redirect response: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Err(e) => Html(render_simple_message(
            &auth::load_sitetitle(&state.base_dir),
            "存檔失敗",
            &e,
        ))
        .into_response(),
    }
}

#[derive(Deserialize)]
pub struct FileSelectorQuery {
    #[serde(rename = "type")]
    file_type: Option<String>,
}

pub async fn file_selector(
    State(state): State<AppState>,
    Query(q): Query<FileSelectorQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !is_admin(&headers) {
        return Redirect::to("/login").into_response();
    }
    let ftype = q.file_type.as_deref().unwrap_or("file");
    let (dir, prefix, exts) = if ftype == "image" {
        (
            state.base_dir.join("images"),
            "/images",
            Some(["jpg", "jpeg", "png", "gif", "webp", "svg"].as_slice()),
        )
    } else {
        (state.base_dir.join("downloads"), "/downloads", None)
    };
    let files = list_files(&dir, exts).unwrap_or_default();
    let mut list = String::new();
    for f in &files {
        list.push_str(&format!(
            r#"<div style="margin:6px 0"><a href="javascript:void(0)" data-url="{}/{}" onclick="selectFile(this.dataset.url)">{}</a></div>"#,
            prefix,
            encode_url(f),
            escape_html(f)
        ));
    }
    if list.is_empty() {
        list = "<p>尚無檔案</p>".into();
    }
    Html(format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>選擇檔案</title></head>
<body style="font-family:sans-serif;padding:15px"><h3>選擇檔案</h3>{list}
<script>
function selectFile(url){{
  try{{
    var p=parent.tinymce.activeEditor.windowManager.getParams();
    if(p&&p.oninsert)p.oninsert(url,{{}});
    parent.tinymce.activeEditor.windowManager.close();
  }}catch(e){{alert(url);}}
}}
</script></body></html>"#,
        list = list
    ))
    .into_response()
}
