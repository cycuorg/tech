//! 內容解析、導覽樹、搜尋

use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

/// 保護 content.htm 的「讀取→修改→寫回」流程。持有時不可呼叫 load_pages()。
static CONTENT_LOCK: Mutex<()> = Mutex::new(());

pub fn lock_content() -> MutexGuard<'static, ()> {
    CONTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 先寫暫存檔再 rename，避免讀者看到寫到一半的檔案。
pub fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!("{}.tmp", SEQ.fetch_add(1, Ordering::Relaxed)));
    fs::write(&tmp, data)?;
    if fs::rename(&tmp, path).is_err() {
        // 部分 Windows 情境下目標被占用時 rename 會失敗，退回直接寫入
        let result = fs::write(path, data);
        let _ = fs::remove_file(&tmp);
        return result;
    }
    Ok(())
}

/// 用於偵測編輯期間內容是否已被別人（或另一分頁）修改。
pub fn content_hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

#[derive(Debug, Clone, Serialize)]
pub struct Page {
    pub title: String,
    pub filename: String,
    pub id: String,
    pub level: usize,
    pub body: String,
    pub index: usize,
    /// 本頁（標題起點）在原始內容中的位元組位置
    pub start: usize,
    /// 原始標題 HTML（保留屬性與行內格式）
    pub heading: String,
}

#[derive(Debug, Clone)]
pub struct NavNode {
    pub page_index: usize,
    pub children: Vec<NavNode>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchPage {
    pub title: String,
    pub text: String,
    pub tags: String,
    pub url: String,
}

pub fn strip_tags(input: &str) -> Result<String, Box<dyn Error>> {
    let re = Regex::new(r"(?s)<[^>]*>")?;
    let text = re.replace_all(input, "");
    Ok(text
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        // &amp; 必須最後解碼，否則 &amp;lt; 會被解碼兩次
        .replace("&amp;", "&"))
}

pub fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub fn slug_filename(title: &str) -> String {
    let invalid = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
    let result: String = title
        .trim()
        .chars()
        .map(|c| {
            if invalid.contains(&c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    // 多數檔案系統單一檔名上限 255 bytes，預留副檔名與序號
    let mut cut = result.len().min(200);
    while !result.is_char_boundary(cut) {
        cut -= 1;
    }
    let result = result[..cut].trim_end_matches([' ', '.']);
    if result.is_empty() {
        return "untitled".to_string();
    }
    // Windows 保留裝置名稱
    let stem = result.split('.').next().unwrap_or_default().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    if reserved {
        format!("_{}", result)
    } else {
        result.to_string()
    }
}

pub fn file_get_contents(path: &Path) -> Result<String, Box<dyn Error>> {
    Ok(fs::read_to_string(path)?)
}

/// 確保每個 H1/H2/H3 都有全站唯一且永久保存的 h000001 型 ID。
/// next_id 存在 config/heading_id_counter.txt，刪除標題也不會回收編號。
pub fn ensure_heading_ids(input: &str, counter_path: &Path) -> Result<String, Box<dyn Error>> {
    let open_re = Regex::new(r"(?is)<h([1-3])\b([^>]*)>")?;
    let id_re = Regex::new(r#"(?i)(^|\s)id\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#)?;
    let valid_re = Regex::new(r"^h[0-9]{6,}$")?;

    let mut next_id = fs::read_to_string(counter_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1);

    // counter 遺失時，從永久登記檔恢復最大流水號（包含已刪除 ID）。
    let registry_path = counter_path.with_file_name("heading_ids.json");
    if let Ok(raw) = fs::read_to_string(registry_path) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(object) = value.as_object() {
                for key in object.keys() {
                    if let Some(n) = key.strip_prefix('h').and_then(|v| v.parse::<u64>().ok()) {
                        next_id = next_id.max(n.saturating_add(1));
                    }
                }
            }
        }
    }

    // 從目前標題 ID 找最大值，避免與既有 ID 衝突。
    for caps in open_re.captures_iter(input) {
        let attrs = caps.get(2).map(|m| m.as_str()).unwrap_or_default();
        if let Some(id_caps) = id_re.captures(attrs) {
            let value = id_caps.get(2).or_else(|| id_caps.get(3)).or_else(|| id_caps.get(4))
                .map(|m| m.as_str()).unwrap_or_default();
            if let Some(n) = value.strip_prefix('h').and_then(|v| v.parse::<u64>().ok()) {
                next_id = next_id.max(n.saturating_add(1));
            }
        }
    }

    let mut used = std::collections::HashSet::<String>::new();
    let mut output = String::with_capacity(input.len() + 128);
    let mut last = 0usize;

    for found in open_re.find_iter(input) {
        output.push_str(&input[last..found.start()]);
        let tag = found.as_str();
        let caps = open_re.captures(tag).ok_or("無法解析標題標籤")?;
        let attrs = caps.get(2).map(|m| m.as_str()).unwrap_or_default();
        let existing = id_re.captures(attrs).and_then(|c| {
            c.get(2).or_else(|| c.get(3)).or_else(|| c.get(4)).map(|m| m.as_str().to_string())
        });

        let id = match existing.clone() {
            Some(id) if valid_re.is_match(&id) && !used.contains(&id) => id,
            _ => {
                let id = loop {
                    let candidate = format!("h{:06}", next_id);
                    next_id = next_id.saturating_add(1);
                    if !used.contains(&candidate) { break candidate; }
                };
                // 移除原本的 id attribute（若有重複或不符合格式），再加入新 ID。
                let cleaned = id_re.replace_all(attrs, "").into_owned();
                output.push_str(&format!("<h{}{} id=\"{}\">", &caps[1], cleaned, id));
                used.insert(id);
                last = found.end();
                continue;
            }
        };
        used.insert(id.clone());
        // 保留原有標籤屬性，只在原有 id 不同時重寫 id。
        let rewritten_attrs = if id_re.is_match(attrs) {
            id_re.replace(attrs, format!("${{1}}id=\"{}\"", id).as_str()).into_owned()
        } else {
            format!("{} id=\"{}\"", attrs, id)
        };
        output.push_str(&format!("<h{}{}>", &caps[1], rewritten_attrs));
        last = found.end();
    }
    output.push_str(&input[last..]);

    if let Some(parent) = counter_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(counter_path, next_id.to_string())?;
    Ok(output)
}

/// 將 H1/H2/H3 的重複標題直接寫成唯一標題，避免表單標題與原始 HTML 不一致。
/// 例如 A、A、A_2、A 會成為 A、A_1、A_2、A_3；若 A_2 重複則成為 A_2_1。
pub fn ensure_unique_heading_titles(input: &str) -> Result<String, Box<dyn Error>> {
    let heading_re = Regex::new(r"(?is)(<h([1-3])\b[^>]*>)(.*?)(</h[1-3]\s*>)")?;
    let mut reserved = std::collections::HashSet::<String>::new();
    for caps in heading_re.captures_iter(input) {
        let title = strip_tags(caps.get(3).map(|m| m.as_str()).unwrap_or_default())?.trim().to_string();
        if !title.is_empty() { reserved.insert(title); }
    }
    let mut used = std::collections::HashSet::<String>::new();
    let mut output = String::with_capacity(input.len() + 64);
    let mut last = 0usize;
    for found in heading_re.captures_iter(input) {
        let whole = found.get(0).unwrap();
        let open = found.get(1).unwrap().as_str();
        let inner = found.get(3).unwrap().as_str();
        let close = found.get(4).unwrap().as_str();
        let title = strip_tags(inner)?.trim().to_string();
        output.push_str(&input[last..whole.start()]);
        if title.is_empty() {
            output.push_str(whole.as_str());
        } else if used.insert(title.clone()) {
            output.push_str(whole.as_str());
        } else {
            let mut n = 1usize;
            let unique = loop {
                let candidate = format!("{}_{}", title, n);
                if !reserved.contains(&candidate) && used.insert(candidate.clone()) { break candidate; }
                n += 1;
            };
            output.push_str(open);
            output.push_str(inner);
            // unique = "標題_n"，只需附加 "_n"（原本會變成 "__n"）
            output.push_str(&escape_html(&unique[title.len()..]));
            output.push_str(close);
        }
        last = whole.end();
    }
    output.push_str(&input[last..]);
    Ok(output)
}

/// 解析已正規化的 content.htm；ID 取自 heading attribute。
pub fn parse_pages(input: &str) -> Result<Vec<Page>, Box<dyn Error>> {
    let heading_re = Regex::new(r"(?is)<h([1-3])\b[^>]*>.*?</h[1-3]\s*>")?;
    let title_re = Regex::new(r"(?is)^<h([1-3])\b([^>]*)>(.*?)</h[1-3]\s*>$")?;
    let id_re = Regex::new(r#"(?i)(^|\s)id\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#)?;

    let mut headings: Vec<(usize, usize, usize, String, String)> = Vec::new();
    for found in heading_re.find_iter(input) {
        let tag = found.as_str();
        let Some(captures) = title_re.captures(tag) else { continue; };
        let level: usize = captures[1].parse()?;
        let attrs = captures.get(2).map(|m| m.as_str()).unwrap_or_default();
        let id = id_re.captures(attrs).and_then(|c| {
            c.get(2).or_else(|| c.get(3)).or_else(|| c.get(4)).map(|m| m.as_str().to_string())
        }).unwrap_or_default();
        let title = strip_tags(&captures[3])?.trim().to_string();
        if title.is_empty() { continue; }
        headings.push((found.start(), found.end(), level, title, id));
    }
    if headings.is_empty() {
        return Err("content.htm 中找不到 h1、h2 或 h3 標題".into());
    }

    // index.html 與 sitemap.html 由轉檔程式使用，不可被頁面標題覆蓋
    let mut used_names: HashSet<String> =
        ["index", "sitemap"].iter().map(|s| s.to_string()).collect();
    let mut pages = Vec::new();

    for i in 0..headings.len() {
        let (start, end, level, title, id) = &headings[i];
        let body_end = headings.get(i + 1).map(|n| n.0).unwrap_or(input.len());
        let body = input[*end..body_end].to_string();
        let unique_title = title.clone();
        let base_name = slug_filename(&unique_title);
        let mut name = base_name.clone();
        let mut n = 2usize;
        while !used_names.insert(name.to_lowercase()) {
            name = format!("{}-{}", base_name, n);
            n += 1;
        }
        let filename = format!("{}.html", name);
        pages.push(Page {
            title: unique_title,
            filename,
            id: id.clone(),
            level: *level,
            body,
            index: i,
            start: *start,
            heading: input[*start..*end].to_string(),
        });
    }
    Ok(pages)
}

pub fn load_pages(content_path: &Path) -> Result<Vec<Page>, Box<dyn Error>> {
    let source = file_get_contents(content_path)?;
    if ensure_unique_heading_titles(&source)? == source {
        return parse_pages(&source);
    }
    // 需要寫回時才上鎖，並重新讀取最新內容
    let _guard = lock_content();
    let source = file_get_contents(content_path)?;
    let normalized = ensure_unique_heading_titles(&source)?;
    if normalized != source {
        // 備份原始內容後再寫回，讓 config/content.htm 與動態編輯標題一致。
        let backup = content_path.with_extension("htm.bak");
        fs::copy(content_path, backup)?;
        atomic_write(content_path, normalized.as_bytes())?;
    }
    parse_pages(&normalized)
}

/// 修復 <pre> / 程式碼區塊內的換行，讓 ViewPage 的 SyntaxHighlighter 能正確分行。
///
/// TinyMCE 與舊版 Rust 存檔常把 pre 內的換行變成 `<br>`、`&#10;` 或 `\r`。
/// SyntaxHighlighter 需要的是真正的 LF 換行字元；若只剩空白或 br 標籤，
/// 整段程式碼會被畫成一行。此函式只改 pre（與 pre 內的 code）區塊，
/// 不碰一般段落的 `<br>`，也不改已跳脫的 `&lt;br&gt;` 文字。
pub fn normalize_preformatted_html(input: &str) -> String {
    // 非貪婪匹配整段 <pre>...</pre>（含屬性、大小寫、跨行）
    let pre_re = Regex::new(r"(?is)(<pre\b[^>]*>)(.*?)(</pre\s*>)")
        .expect("valid pre block regex");
    // <br>、<br/>、<br />、<BR class="...">，後面可接一組既有換行
    let br_re = Regex::new(r"(?i)<br\s*/?\s*(?:\s[^>]*)?>(?:\r\n|\n|\r)?")
        .expect("valid br regex");
    // HTML 換行實體（TinyMCE entity_encoding 有時會產生）
    let entity_nl_re = Regex::new(r"(?i)(?:&#10;|&#x0a;|&#13;|&#x0d;|&NewLine;)")
        .expect("valid newline entity regex");

    pre_re
        .replace_all(input, |caps: &regex::Captures<'_>| {
            let open = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
            let inner = caps.get(2).map(|m| m.as_str()).unwrap_or_default();
            let close = caps.get(3).map(|m| m.as_str()).unwrap_or_default();

            // 1) <br> → 真正換行（不要留下多餘空白行以外的殘渣）
            let inner = br_re.replace_all(inner, "\n");
            // 2) 換行實體 → LF
            let inner = entity_nl_re.replace_all(&inner, "\n");
            // 3) 統一 CRLF / CR → LF
            let inner = inner.replace("\r\n", "\n").replace('\r', "\n");
            // 4) 不要把 &nbsp; 留在程式碼縮排位置（改成一般空白，避免 SH 把行黏在一起）
            let inner = inner.replace('\u{00a0}', " ").replace("&nbsp;", " ");

            format!("{}{}{}", open, inner, close)
        })
        .into_owned()
}

/// 移除 pre 上 TinyMCE 留下的 contenteditable，避免 ViewPage 行為異常
/// （regex crate 不支援 backreference，故不使用 \2）
pub fn strip_pre_contenteditable(input: &str) -> String {
    let re_dq = Regex::new(r#"(?i)\s*contenteditable\s*=\s*"[^"]*""#)
        .expect("valid contenteditable dq regex");
    let re_sq = Regex::new(r#"(?i)\s*contenteditable\s*=\s*'[^']*'"#)
        .expect("valid contenteditable sq regex");
    let re_uq = Regex::new(r"(?i)\s*contenteditable\s*=\s*[^\s>]+")
        .expect("valid contenteditable uq regex");
    let pre_open = Regex::new(r"(?is)<pre\b[^>]*>").expect("valid pre open regex");
    pre_open
        .replace_all(input, |caps: &regex::Captures<'_>| {
            let tag = caps.get(0).map(|m| m.as_str()).unwrap_or_default();
            let tag = re_dq.replace_all(tag, "");
            let tag = re_sq.replace_all(&tag, "");
            re_uq.replace_all(&tag, "").into_owned()
        })
        .into_owned()
}

/// 建立巢狀導覽樹（有效 HTML 結構，供左拉選單 CSS）
pub fn build_navigation_tree(pages: &[Page]) -> Vec<NavNode> {
    fn insert(nodes: &mut Vec<NavNode>, page_index: usize, depth: usize) {
        if depth <= 1 || nodes.is_empty() {
            nodes.push(NavNode {
                page_index,
                children: Vec::new(),
            });
            return;
        }
        if let Some(last) = nodes.last_mut() {
            insert(&mut last.children, page_index, depth - 1);
        }
    }
    let mut roots = Vec::new();
    for (index, page) in pages.iter().enumerate() {
        insert(&mut roots, index, page.level.clamp(1, 3));
    }
    roots
}

/// 左側 css3menu1：正確巢狀 ul/li，連結一律 /get_page/標題
pub fn render_side_menu(pages: &[Page]) -> String {
    fn render_nodes(nodes: &[NavNode], pages: &[Page], out: &mut String) {
        for node in nodes {
            let page = &pages[node.page_index];
            let href = format!("/get_page/{}", encode_url(&page.title));
            out.push_str("<li>");
            out.push_str(&format!(
                "<a href=\"{}\">{}</a>",
                href,
                escape_html(&page.title)
            ));
            if !node.children.is_empty() {
                out.push_str("<ul>");
                render_nodes(&node.children, pages, out);
                out.push_str("</ul>");
            }
            out.push_str("</li>");
        }
    }
    let tree = build_navigation_tree(pages);
    let mut html = String::from("<ul id=\"css3menu1\" class=\"topmenu\">");
    render_nodes(&tree, pages, &mut html);
    html.push_str("</ul>");
    html
}

pub fn search_content(pages: &[Page], keyword: &str) -> Vec<(String, String)> {
    let kw = keyword.trim().to_lowercase();
    if kw.is_empty() {
        return vec![];
    }
    let mut results = Vec::new();
    for page in pages {
        let title_l = page.title.to_lowercase();
        let body_plain = strip_tags(&page.body).unwrap_or_default().to_lowercase();
        if title_l.contains(&kw) || body_plain.contains(&kw) {
            let snippet: String = body_plain.chars().take(160).collect();
            let snippet = if body_plain.chars().count() > 160 {
                format!("{}...", snippet)
            } else {
                snippet
            };
            results.push((page.title.clone(), snippet));
        }
    }
    results
}

pub fn list_files(dir: &Path, extensions: Option<&[&str]>) -> Result<Vec<String>, Box<dyn Error>> {
    let mut files = Vec::new();
    if !dir.exists() {
        return Ok(files);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if let Some(exts) = extensions {
            if let Some(ext) = path.extension() {
                let ext = ext.to_string_lossy().to_lowercase();
                if exts.iter().any(|e| *e == ext) {
                    files.push(name);
                }
            }
        } else {
            files.push(name);
        }
    }
    files.sort();
    Ok(files)
}

/// 將標題編碼成可安全放入 URL path segment 的字串。
///
/// HTTP Header（例如 Location）只能包含合法的 Header 位元組；直接把中文、
/// CR/LF 或其他控制字元放進 Location 會造成 InvalidHeaderValue。
/// 這裡以 UTF-8 位元組做百分比編碼，decode_url() 會還原原始標題。
pub fn encode_url(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            // 保留舊版常見 URL 字元的編碼行為；其他保留字元也編碼，
            // 避免標題中的斜線、問號等改變 URL 結構。
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

pub fn decode_url(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let raw = s.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(hex) = std::str::from_utf8(&raw[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    bytes.push(v);
                    i += 3;
                    continue;
                }
            }
        } else if raw[i] == b'+' {
            bytes.push(b' ');
            i += 1;
            continue;
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8(bytes).unwrap_or_else(|_| s.to_string())
}


#[cfg(test)]
mod preformatted_tests {
    use super::normalize_preformatted_html;

    #[test]
    fn url_encoding_is_ascii_safe_and_round_trips_chinese_titles() {
        let title = "老子道德經研究 / A&B? 100%";
        let encoded = super::encode_url(title);
        assert!(encoded.is_ascii());
        assert!(!encoded.contains(' '));
        assert!(!encoded.contains('/'));
        assert_eq!(super::decode_url(&encoded), title);
    }

    #[test]
    fn url_encoding_escapes_header_control_characters() {
        let encoded = super::encode_url("title\r\nX-Evil: value");
        assert!(encoded.is_ascii());
        assert!(!encoded.contains('\r'));
        assert!(!encoded.contains('\n'));
        assert_eq!(super::decode_url(&encoded), "title\r\nX-Evil: value");
    }

    #[test]
    fn converts_legacy_br_inside_pre_to_real_newlines() {
        let input = r#"<p>outside<br>still outside</p><pre class="brush: rust">fn main() {<br />
    println!("hello");<BR>
 }</pre>"#;
        let output = normalize_preformatted_html(input);
        assert_eq!(
            output,
            "<p>outside<br>still outside</p><pre class=\"brush: rust\">fn main() {\n    println!(\"hello\");\n }</pre>"
        );
    }

    #[test]
    fn keeps_escaped_br_text_and_pre_whitespace() {
        let input = "<pre>one\r\ntwo\rthree &lt;br&gt;  </pre>";
        let output = normalize_preformatted_html(input);
        assert_eq!(output, "<pre>one\ntwo\nthree &lt;br&gt;  </pre>");
    }

    #[test]
    fn duplicate_titles_get_single_underscore_suffix() {
        let out = super::ensure_unique_heading_titles("<h1>A</h1><h1>A</h1>").unwrap();
        assert_eq!(out, "<h1>A</h1><h1>A_1</h1>");
    }

    #[test]
    fn data_id_is_not_treated_as_id_and_reserved_filenames_are_avoided() {
        let pages = super::parse_pages("<h1 data-id=\"x\">index</h1>").unwrap();
        assert_eq!(pages[0].id, "");
        assert_eq!(pages[0].filename, "index-2.html");
    }

    #[test]
    fn strip_tags_decodes_entities_only_once() {
        assert_eq!(super::strip_tags("&amp;lt;").unwrap(), "&lt;");
    }

    #[test]
    fn leaves_content_without_pre_unchanged() {
        let input = "<p>one<br>two</p>";
        assert_eq!(normalize_preformatted_html(input), input);
    }

    #[test]
    fn converts_newline_entities_inside_pre() {
        let input = "<pre class=\"brush: python\">a&#10;b&#13;c</pre>";
        let output = normalize_preformatted_html(input);
        assert_eq!(output, "<pre class=\"brush: python\">a\nb\nc</pre>");
    }

    #[test]
    fn converts_nbsp_inside_pre_to_space() {
        let input = "<pre>a&nbsp;&nbsp;b</pre>";
        let output = normalize_preformatted_html(input);
        assert_eq!(output, "<pre>a  b</pre>");
    }
}
