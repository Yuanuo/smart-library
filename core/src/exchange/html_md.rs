//! HTML and kmind conversion to Markdown / mind maps.

use super::*;

#[derive(Default)]
pub(super) struct Conv {
    pub(super) out: String,
    pub(super) notes: Vec<String>,
    /// old-format articles: pictures embedded as base64 and `note` marks are kept
    pub(super) legacy: bool,
    pub(super) pictures: Vec<(String, Vec<u8>)>,
}

pub(super) fn has_class(e: &Element, c: &str) -> bool {
    e.attr("class").is_some_and(|v| v.split_whitespace().any(|t| t == c))
}

pub(super) fn clean(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '\r' | '\n' | '\t')).collect()
}

impl Conv {
    pub(super) fn push_block(&mut self, s: &str) {
        let s = s.trim();
        if !s.is_empty() {
            self.out.push_str(s);
            self.out.push_str("\n\n");
        }
    }

    pub(super) fn note(&mut self, text: &str) -> String {
        let t = clean(text).trim().to_string();
        if t.is_empty() {
            return String::new();
        }
        self.notes.push(t);
        format!("[^{}]", self.notes.len())
    }

    /// A picture of a legacy article (`src="data:image/png;base64,…"`) kept as an attachment.
    pub(super) fn picture(&mut self, e: &Element) -> Option<String> {
        if !self.legacy {
            return None;
        }
        let (mime, bytes) = data_uri(e.attr("src")?)?;
        let name = crate::attach::name_for(&bytes, &mime).ok()?;
        if !self.pictures.iter().any(|(n, _)| *n == name) {
            self.pictures.push((name.clone(), bytes));
        }
        Some(name)
    }

    pub(super) fn inline(&mut self, e: &Element, out: &mut String) {
        for n in &e.children {
            match n {
                Node::Text(t) => out.push_str(&clean(t)),
                Node::Element(c) => self.inline_el(c, out),
            }
        }
    }

    pub(super) fn inline_el(&mut self, e: &Element, out: &mut String) {
        match e.name.as_str() {
            "br" => out.push_str("  \n"),
            "img" => match self.picture(e) {
                Some(name) => out.push_str(&format!("\n![](attach:{})\n", name)),
                None => out.push_str("[图]"),
            },
            "a" if self.legacy && (e.attr("data-note").is_some() || e.attr("note").is_some()) => {
                let key = e.attr("data-note").or(e.attr("note")).unwrap_or("");
                self.inline(e, out);
                // "@1": the old program kept only the number of the note in the file
                let text = if key.starts_with('@') { format!("标注 {}", key) } else { key.to_string() };
                out.push_str(&self.note(&text));
            }
            "a" if self.legacy && e.attr("href").is_some_and(|h| h.starts_with("http://") || h.starts_with("https://")) => {
                let mut t = String::new();
                self.inline(e, &mut t);
                let t = t.replace(['[', ']'], "");
                let href = e.attr("href").unwrap_or("").replace(' ', "%20").replace(')', "%29");
                if t.trim().is_empty() {
                    out.push_str(&href);
                } else {
                    out.push_str(&format!("[{}]({})", t, href));
                }
            }
            "b" | "strong" => {
                out.push_str("**");
                self.inline(e, out);
                out.push_str("**");
            }
            "em" | "i" => {
                out.push('*');
                self.inline(e, out);
                out.push('*');
            }
            "a" if e.attr("data-src").is_some_and(|s| s.starts_with("smartlib://")) => {
                let mut t = String::new();
                self.inline(e, &mut t);
                let t = t.replace(['[', ']'], "");
                out.push_str(&format!("[{}]({})", t, e.attr("data-src").unwrap_or("").replace('*', "%2A")));
            }
            "span" => {
                if has_class(e, "lb") {
                    return;
                }
                if has_class(e, "note") {
                    // CBETA note: the CBETA text, the original note
                    let cb = e.elements().find(|c| has_class(c, "nb-cb")).map(|c| c.text());
                    let orig = e.elements().find(|c| has_class(c, "nb-orig")).map(|c| c.text());
                    let text = match (cb.filter(|t| !t.is_empty()), orig.filter(|t| !t.is_empty())) {
                        (Some(c), Some(o)) => format!("CBETA：{}　原编注：{}", c, o),
                        (Some(c), None) => format!("CBETA：{}", c),
                        (None, Some(o)) => format!("原编注：{}", o),
                        (None, None) => String::new(),
                    };
                    out.push_str(&self.note(&text));
                } else if has_class(e, "fn") {
                    out.push_str(&self.note(e.attr("data-fn").unwrap_or("")));
                } else if has_class(e, "app") && has_class(e, "v") {
                    self.inline(e, out);
                    out.push_str(&self.note(&format!("异读：{}", e.attr("title").unwrap_or(""))));
                } else if has_class(e, "tt") {
                    self.inline(e, out);
                    out.push_str(&self.note(&format!("对照：{}", e.attr("title").unwrap_or(""))));
                } else if has_class(e, "hi") && has_class(e, "r-bold") {
                    out.push_str("**");
                    self.inline(e, out);
                    out.push_str("**");
                } else {
                    self.inline(e, out);
                }
            }
            _ => self.inline(e, out),
        }
    }

    /// The blocks of an element: text and inline elements between blocks form a paragraph.
    pub(super) fn blocks(&mut self, e: &Element) {
        let mut pending = String::new();
        for n in &e.children {
            match n {
                Node::Text(t) => pending.push_str(&clean(t)),
                Node::Element(c) => {
                    if self.block_el(c, &mut pending) {
                        continue;
                    }
                    self.inline_el(c, &mut pending);
                }
            }
        }
        let rest = std::mem::take(&mut pending);
        self.push_block(&rest);
    }

    /// A block element is written out (after the paragraph before it); false for inline ones.
    pub(super) fn block_el(&mut self, e: &Element, pending: &mut String) -> bool {
        let name = e.name.as_str();
        let is_block = matches!(name, "p" | "div" | "ul" | "ol" | "li" | "table" | "tr" | "blockquote" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
        if !is_block {
            return false;
        }
        let before = std::mem::take(pending);
        self.push_block(&before);
        match name {
            "div" if has_class(e, "head") => {
                let level = e
                    .attr("class")
                    .and_then(|c| c.split_whitespace().find_map(|t| t.strip_prefix('h').and_then(|n| n.parse::<usize>().ok())))
                    .unwrap_or(2)
                    .clamp(1, 6);
                let mut t = String::new();
                self.inline(e, &mut t);
                if !t.trim().is_empty() {
                    self.push_block(&format!("{} {}", "#".repeat(level), t.trim()));
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level: usize = name[1..].parse().unwrap_or(2);
                let mut t = String::new();
                self.inline(e, &mut t);
                self.push_block(&format!("{} {}", "#".repeat(level), t.trim()));
            }
            "p" | "blockquote" => {
                let mut t = String::new();
                self.inline(e, &mut t);
                let quote = name == "blockquote" || has_class(e, "quote");
                let text = t.trim_matches(|c: char| c == ' ' || c == '\n');
                if quote {
                    let q: Vec<String> = text.lines().map(|l| format!("> {}", l.trim())).collect();
                    self.push_block(&q.join("\n"));
                } else {
                    self.push_block(text);
                }
            }
            "li" => {
                let mut t = String::new();
                self.inline(e, &mut t);
                self.push_block(&format!("- {}", t.trim()));
            }
            "tr" => {
                let cells: Vec<String> = e
                    .elements()
                    .filter(|c| c.name == "td" || c.name == "th")
                    .map(|c| {
                        let mut t = String::new();
                        self.inline(c, &mut t);
                        t.trim().to_string()
                    })
                    .collect();
                self.push_block(&cells.join(" | "));
            }
            // containers: ul, ol, table, div ...
            _ => self.blocks(e),
        }
        true
    }
}

/// Rendered article / volume HTML to Markdown (see the module comment).
pub fn html_to_md(html: &str) -> String {
    convert(html, false).0
}

pub(super) type Pictures = Vec<(String, Vec<u8>)>;

/// Markdown, the pictures (name, bytes), and the `<meta name=value>` pairs of the head.
pub(super) fn convert(html: &str, legacy: bool) -> (String, Pictures, Vec<(String, String)>) {
    let root = markup::parse(html);
    let body = root.find_descendant("body").unwrap_or(&root);
    let mut c = Conv { legacy, ..Conv::default() };
    c.blocks(body);
    let mut s = c.out.trim().to_string();
    if !c.notes.is_empty() {
        s.push_str("\n\n");
        for (i, n) in c.notes.iter().enumerate() {
            s.push_str(&format!("[^{}]: {}\n", i + 1, n));
        }
    }
    let metas = root
        .find_descendant("head")
        .map(|h| h.all("meta").filter_map(|m| m.attrs.iter().find(|(k, _)| k != "charset").map(|(k, v)| (k.clone(), v.clone()))).collect())
        .unwrap_or_default();
    (s, c.pictures, metas)
}

/// The properties an old file's meta data gives: `library` = 藏经, `catalog` (+ `album`
/// below it) = 部类, `period` = 时域, `author` = 人物. Other keys (id, searchable …) are dropped.
pub(super) fn legacy_dims(metas: &[(String, String)]) -> Vec<(String, String)> {
    let first = |k: &str| metas.iter().find(|(n, v)| n == k && !v.trim().is_empty()).map(|(_, v)| v.trim().to_string());
    let mut out = Vec::new();
    for (k, v) in metas {
        let dim = match k.as_str() {
            "library" => "canon",
            "period" => "period",
            "author" => "person",
            _ => continue,
        };
        out.push((dim.to_string(), v.clone()));
    }
    if let Some(c) = first("catalog") {
        out.push(("bulei".into(), match first("album") { Some(a) => format!("{}/{}", c, a), None => c }));
    }
    out
}

/// `data:image/png;base64,AAAA` -> (mime, bytes)
pub(super) fn data_uri(src: &str) -> Option<(String, Vec<u8>)> {
    let rest = src.trim().strip_prefix("data:")?;
    let (head, data) = rest.split_once(',')?;
    if !head.contains(";base64") {
        return None;
    }
    let mime = head.split(';').next().unwrap_or("").to_string();
    Some((mime, base64_decode(data)?))
}

pub(super) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\r' | b'\n' | b'\t' => continue,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

pub type KmindConverted = (String, Pictures, Vec<(String, String)>);
pub type AttachFn<'a> = dyn FnMut(&str, Vec<u8>) -> Result<(), String> + 'a;

/// A KeepMinding / KityMinder file (`.kmind` of the old program) as the data of a Mind-Elixir
/// map, and the pictures (embedded as base64) it had.
pub fn kmind_to_mindmap(text: &str) -> Result<KmindConverted, String> {
    struct Ctx {
        next: u64,
        pictures: Pictures,
    }
    fn node(n: &Value, ctx: &mut Ctx) -> Value {
        let d = &n["data"];
        ctx.next += 1;
        let mut out = json!({ "id": format!("k{:x}", ctx.next), "topic": d["text"].as_str().unwrap_or("") });
        let mut tags: Vec<String> = d["resource"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        if let Some(p) = d["priority"].as_u64() {
            tags.push(format!("优先级{}", p));
        }
        if let Some(p) = d["progress"].as_u64() {
            tags.push(format!("进度{}", p));
        }
        if !tags.is_empty() {
            out["tags"] = json!(tags);
        }
        if let Some(l) = d["hyperlink"].as_str().filter(|l| !l.is_empty()) {
            out["hyperLink"] = json!(l);
        }
        if let Some(src) = d["image"].as_str() {
            if let Some((mime, bytes)) = data_uri(src) {
                if let Ok(name) = crate::attach::name_for(&bytes, &mime) {
                    let size = &d["imageSize"];
                    out["image"] = json!({
                        "url": format!("attach:{}", name),
                        "width": size["width"].as_u64().unwrap_or(120),
                        "height": size["height"].as_u64().unwrap_or(90),
                    });
                    if !ctx.pictures.iter().any(|(n, _)| *n == name) {
                        ctx.pictures.push((name, bytes));
                    }
                }
            } else if src.starts_with("http") {
                out["image"] = json!({ "url": src, "width": 120, "height": 90 });
            }
        }
        let mut kids: Vec<Value> = n["children"].as_array().map(|a| a.iter().map(|c| node(c, ctx)).collect()).unwrap_or_default();
        // the note of a node becomes a first child that says so
        if let Some(note) = d["note"].as_str().filter(|t| !t.trim().is_empty()) {
            ctx.next += 1;
            kids.insert(0, json!({ "id": format!("k{:x}", ctx.next), "topic": format!("注：{}", note.trim()) }));
        }
        if !kids.is_empty() {
            out["children"] = json!(kids);
        }
        out
    }
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("脑图文件不对：{}", e))?;
    if !v["root"].is_object() {
        return Err("脑图文件不对：没有 root".into());
    }
    let mut ctx = Ctx { next: 0, pictures: Vec::new() };
    let mut root = node(&v["root"], &mut ctx);
    root["id"] = json!("root");
    root["root"] = json!(true);
    // template "right": all branches on the right side
    if v["template"].as_str() == Some("right") {
        if let Some(kids) = root["children"].as_array_mut() {
            for k in kids {
                k["direction"] = json!(1);
            }
        }
    }
    // the file's `metadata`: {"library": ["…"], "catalog": ["…"], …}
    let mut metas = Vec::new();
    if let Some(m) = v["metadata"].as_object() {
        for (k, val) in m {
            let list: Vec<&str> = match val {
                Value::Array(a) => a.iter().filter_map(|x| x.as_str()).collect(),
                Value::String(t) => vec![t.as_str()],
                _ => vec![],
            };
            metas.extend(list.into_iter().map(|t| (k.clone(), t.to_string())));
        }
    }
    Ok((json!({ "nodeData": root }).to_string(), ctx.pictures, metas))
}
