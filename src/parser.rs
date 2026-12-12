//! Toolify XML 与 OpenAI 工具调用之间的完整解析和增量转换.
//!
//! 依赖仅为 serde_json. feed 不隐藏错误: 首个错误保留到 finish 返回.

use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Content(String),
    ToolDelta(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Content,
    AwaitRoot,
    Xml,
    Done,
}

/// 状态保留在分块之间, 不重新解析已经消费的正文或参数.
pub struct StreamParser {
    trigger: String,
    phase: Phase,
    buffer: String,
    think_depth: usize,
    xml_think_depth: usize,
    stack: Vec<String>,
    cdata: bool,
    call: Option<Call>,
    scalar: String,
    count: usize,
    error: Option<String>,
    finished: bool,
}

#[derive(Default)]
struct Call {
    name: Option<String>,
    index: Option<usize>,
    pending: String,
    args_seen: bool,
    tool_seen: bool,
    json: Option<JsonObject>,
    legacy_count: usize,
}

/// 只跟踪对象边界和字符串转义, 完整语法在参数结束时交给 serde_json 校验.
#[derive(Default)]
struct JsonObject {
    prefix: String,
    raw: String,
    trailer: String,
    started: bool,
    complete: bool,
    in_string: bool,
    escape: bool,
    depth: usize,
    fenced: bool,
}

impl JsonObject {
    fn feed(&mut self, text: &str) -> Result<String, String> {
        let mut out = String::new();
        for ch in text.chars() {
            if self.complete {
                self.trailer.push(ch);
                continue;
            }
            if !self.started {
                if ch != '{' {
                    self.prefix.push(ch);
                    let p = self.prefix.trim_start();
                    if !p.is_empty() && !p.starts_with('`') {
                        return Err("args_json must contain a JSON object".into());
                    }
                    continue;
                }
                let p = self.prefix.trim();
                if !p.is_empty() {
                    let header = p.strip_prefix("```")
                        .ok_or("invalid JSON markdown fence")?;
                    if !header.trim().chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                        return Err("invalid JSON markdown fence".into());
                    }
                    self.fenced = true;
                }
                self.started = true;
            }
            self.raw.push(ch);
            out.push(ch);
            if self.in_string {
                if self.escape {
                    self.escape = false;
                } else if ch == '\\' {
                    self.escape = true;
                } else if ch == '"' {
                    self.in_string = false;
                }
            } else {
                match ch {
                    '"' => self.in_string = true,
                    '{' => self.depth += 1,
                    '}' => {
                        self.depth = self.depth.checked_sub(1).ok_or("unbalanced JSON object")?;
                        if self.depth == 0 {
                            self.complete = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(out)
    }

    fn finish(&mut self) -> Result<String, String> {
        if !self.started {
            let p = self.prefix.trim();
            if !p.is_empty() && p != "```" && p != "```json" && p != "```json\n```" {
                return Err("invalid or empty JSON markdown fence".into());
            }
            self.raw = "{}".into();
            self.complete = true;
            return Ok("{}".into());
        }
        if !self.complete {
            return Err("truncated JSON object in args_json".into());
        }
        let tail = self.trailer.trim();
        if !(tail.is_empty() || self.fenced && tail == "```") {
            return Err("unexpected text after JSON object".into());
        }
        let value: Value = serde_json::from_str(&self.raw)
            .map_err(|e| format!("invalid args_json: {e}"))?;
        if !value.is_object() {
            return Err("args_json must contain a JSON object".into());
        }
        Ok(String::new())
    }
}

impl StreamParser {
    pub fn new(trigger: &str) -> Self {
        Self {
            trigger: trigger.into(), phase: Phase::Content, buffer: String::new(),
            think_depth: 0, xml_think_depth: 0, stack: Vec::new(), cdata: false,
            call: None, scalar: String::new(), count: 0, error: None, finished: false,
        }
    }

    pub fn has_calls(&self) -> bool {
        self.count != 0
    }

    /// 错误发生后不再输出事件, finish 必须由调用者检查.
    pub fn feed(&mut self, text: &str) -> Vec<StreamEvent> {
        if self.finished || self.error.is_some() || self.phase == Phase::Done {
            return Vec::new();
        }
        self.buffer.push_str(text);
        let mut events = Vec::new();
        if let Err(error) = self.process(&mut events) {
            self.error = Some(error);
            self.buffer.clear();
        }
        events
    }

    pub fn finish(&mut self) -> Result<Vec<StreamEvent>, String> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if self.finished {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        if let Err(error) = self.process(&mut events) {
            self.error = Some(error.clone());
            return Err(error);
        }
        let result = match self.phase {
            Phase::Content => {
                content_event(&mut events, &self.buffer);
                self.buffer.clear();
                Ok(events)
            }
            Phase::Done => Ok(events),
            Phase::AwaitRoot => Err("trigger found without a function_calls element".into()),
            Phase::Xml => Err(format!("truncated XML, unclosed element: {}",
                self.stack.last().map(String::as_str).unwrap_or("function_calls"))),
        };
        self.finished = true;
        if let Err(error) = &result {
            self.error = Some(error.clone());
        }
        result
    }

    fn process(&mut self, events: &mut Vec<StreamEvent>) -> Result<(), String> {
        // 移出输入缓冲区以便在处理 token 时独立修改解析状态.
        let input = std::mem::take(&mut self.buffer);
        let mut pos = 0;
        let result = (|| {
            while pos < input.len() {
                let rest = &input[pos..];
                match self.phase {
                    Phase::Content | Phase::AwaitRoot => {
                        let visible = self.phase == Phase::Content;
                        if rest.starts_with("<think>") {
                            self.think_depth += 1;
                            if visible { content_event(events, "<think>"); }
                            pos += 7;
                        } else if rest.starts_with("</think>") {
                            self.think_depth = self.think_depth.saturating_sub(1);
                            if visible { content_event(events, "</think>"); }
                            pos += 8;
                        } else if visible && self.think_depth == 0 && !self.trigger.is_empty()
                            && rest.starts_with(&self.trigger) {
                            pos += self.trigger.len();
                            self.phase = Phase::AwaitRoot;
                        } else if !visible && self.think_depth == 0
                            && (rest.starts_with("<function_calls>") || rest.starts_with("<function_calls/")
                                || rest.starts_with("<function_calls ") || rest.starts_with("<function_calls\n")
                                || rest.starts_with("<function_calls\t") || rest.starts_with("<function_calls\r")) {
                            self.phase = Phase::Xml;
                        } else if strict_prefix(rest, "<think>") || strict_prefix(rest, "</think>")
                            || (visible && self.think_depth == 0 && strict_prefix(rest, &self.trigger))
                            || (!visible && self.think_depth == 0 && strict_prefix(rest, "<function_calls>")) {
                            break;
                        } else {
                            let ch = rest.chars().next().unwrap();
                            if visible { content_event(events, &rest[..ch.len_utf8()]); }
                            pos += ch.len_utf8();
                        }
                    }
                    Phase::Done => {
                        // 工具区之后的文本也不进入正文, 与上游流行为一致.
                        pos = input.len();
                    }
                    Phase::Xml => {
                        if self.cdata {
                            let (n, ended) = match rest.find("]]>") {
                                Some(n) => (n, true),
                                None => (rest.len() - suffix_prefix_len(rest, "]]>"), false),
                            };
                            self.text(&rest[..n], events)?;
                            pos += n;
                            if ended {
                                pos += 3;
                                self.cdata = false;
                            } else { break; }
                        } else if rest.starts_with("<![CDATA[") {
                            if !self.scalar_context() && self.xml_think_depth == 0 {
                                return Err("CDATA outside a scalar element".into());
                            }
                            self.cdata = true;
                            pos += 9;
                        } else if rest.starts_with("<!--") {
                            if let Some(n) = rest.find("-->") {
                                if rest[4..n].contains("--") { return Err("invalid XML comment".into()); }
                                pos += n + 3;
                            } else { break; }
                        } else if strict_prefix(rest, "<![CDATA[") || strict_prefix(rest, "<!--") {
                            break;
                        } else if rest.starts_with('<') {
                            let Some(end) = tag_end(rest) else { break; };
                            let (name, closing, empty) = parse_tag(&rest[1..end])?;
                            if closing { self.close(&name, events)?; }
                            else {
                                self.open(&name, events)?;
                                if empty { self.close(&name, events)?; }
                            }
                            pos += end + 1;
                        } else if rest.starts_with('&') {
                            match entity(rest)? {
                                Some((n, decoded)) => {
                                    self.text(&decoded, events)?;
                                    pos += n;
                                }
                                None => break,
                            }
                        } else {
                            let n = rest.find(['<', '&']).unwrap_or(rest.len());
                            self.text(&rest[..n], events)?;
                            pos += n;
                        }
                    }
                }
            }
            Ok(())
        })();
        if self.phase != Phase::Done && result.is_ok() {
            self.buffer.push_str(&input[pos..]);
        }
        result
    }

    fn scalar_context(&self) -> bool {
        matches!(self.stack.last().map(String::as_str), Some("tool" | "args_json"))
            || self.stack.len() == 4
    }

    fn open(&mut self, name: &str, events: &mut Vec<StreamEvent>) -> Result<(), String> {
        if self.xml_think_depth > 0 || name == "think" && !self.scalar_context() {
            if name != "think" { return Err("unexpected element inside think block".into()); }
            self.xml_think_depth += 1;
            return Ok(());
        }
        let parent = self.stack.last().map(String::as_str);
        match (parent, name) {
            (None, "function_calls") => {}
            (Some("function_calls"), "function_call") => self.call = Some(Call::default()),
            (Some("function_call"), "tool") => {
                let call = self.call.as_mut().unwrap();
                if call.tool_seen { return Err("duplicate tool element".into()); }
                call.tool_seen = true;
                self.scalar.clear();
            }
            (Some("function_call"), "args_json" | "args") => {
                let call = self.call.as_mut().unwrap();
                if call.args_seen { return Err("duplicate argument element".into()); }
                call.args_seen = true;
                if name == "args_json" { call.json = Some(JsonObject::default()); }
                else { self.arguments("{", events); }
            }
            (Some("args"), _) if self.stack.len() == 3 => self.scalar.clear(),
            _ => return Err(format!("unexpected XML element <{name}>")),
        }
        self.stack.push(name.into());
        Ok(())
    }

    fn close(&mut self, name: &str, events: &mut Vec<StreamEvent>) -> Result<(), String> {
        if self.xml_think_depth > 0 {
            if name != "think" { return Err(format!("unexpected closing element </{name}>")); }
            self.xml_think_depth -= 1;
            return Ok(());
        }
        if self.stack.last().map(String::as_str) != Some(name) {
            return Err(format!("mismatched closing element </{name}>"));
        }
        // legacy 参数名称允许与协议元素同名, 必须先按深度判别.
        if self.stack.len() == 4 {
            let value = serde_json::from_str::<Value>(&self.scalar)
                .unwrap_or_else(|_| Value::String(self.scalar.clone()));
            let count = self.call.as_ref().unwrap().legacy_count;
            let key = serde_json::to_string(name).map_err(|e| e.to_string())?;
            let chunk = format!("{}{key}:{value}", if count == 0 { "" } else { "," });
            self.call.as_mut().unwrap().legacy_count += 1;
            self.arguments(&chunk, events);
            self.scalar.clear();
        } else {
            match name {
                "tool" => {
                    let name = self.scalar.trim().to_owned();
                    if name.is_empty() { return Err("empty tool name".into()); }
                    self.call.as_mut().unwrap().name = Some(name);
                    self.scalar.clear();
                    let pending = std::mem::take(&mut self.call.as_mut().unwrap().pending);
                    self.arguments(&pending, events);
                }
                "args_json" => {
                    let tail = self.call.as_mut().unwrap().json.as_mut().unwrap().finish()?;
                    self.arguments(&tail, events);
                }
                "args" => self.arguments("}", events),
                "function_call" => {
                    if self.call.as_ref().unwrap().name.is_none() {
                        return Err("function_call is missing a tool name".into());
                    }
                    if !self.call.as_ref().unwrap().args_seen { self.arguments("{}", events); }
                    self.call = None;
                }
                "function_calls" => self.phase = Phase::Done,
                _ => return Err(format!("unexpected closing element </{name}>")),
            }
        }
        self.stack.pop();
        Ok(())
    }

    fn text(&mut self, text: &str, events: &mut Vec<StreamEvent>) -> Result<(), String> {
        if !text.chars().all(xml_char) { return Err("invalid XML character".into()); }
        if self.xml_think_depth > 0 { return Ok(()); }
        if self.stack.len() == 4 || self.stack.last().map(String::as_str) == Some("tool") {
            self.scalar.push_str(text);
        } else if self.stack.last().map(String::as_str) == Some("args_json") {
            let chunk = self.call.as_mut().unwrap().json.as_mut().unwrap().feed(text)?;
            self.arguments(&chunk, events);
        } else if !text.trim().is_empty() {
            return Err("unexpected text between XML elements".into());
        }
        Ok(())
    }

    fn arguments(&mut self, chunk: &str, events: &mut Vec<StreamEvent>) {
        if chunk.is_empty() { return; }
        let call = self.call.as_mut().unwrap();
        let Some(name) = call.name.as_ref() else {
            call.pending.push_str(chunk);
            return;
        };
        let index = match call.index {
            Some(index) => index,
            None => {
                let index = self.count;
                self.count += 1;
                call.index = Some(index);
                events.push(StreamEvent::ToolDelta(json!({
                    "index": index, "id": call_id(), "type": "function",
                    "function": {"name": name, "arguments": ""}
                })));
                index
            }
        };
        // 同一次 feed 内连续参数合并, 跨 feed 仍实时返回增量.
        if let Some(StreamEvent::ToolDelta(last)) = events.last_mut() {
            if last.get("id").is_none() && last["index"].as_u64() == Some(index as u64) {
                if let Some(s) = last["function"]["arguments"].as_str() {
                    last["function"]["arguments"] = Value::String(format!("{s}{chunk}"));
                    return;
                }
            }
        }
        events.push(StreamEvent::ToolDelta(json!({"index": index, "function": {"arguments": chunk}})));
    }
}

fn content_event(events: &mut Vec<StreamEvent>, text: &str) {
    if text.is_empty() { return; }
    if let Some(StreamEvent::Content(last)) = events.last_mut() { last.push_str(text); }
    else { events.push(StreamEvent::Content(text.into())); }
}

fn strict_prefix(text: &str, marker: &str) -> bool {
    !text.is_empty() && text.len() < marker.len() && marker.starts_with(text)
}

fn suffix_prefix_len(text: &str, marker: &str) -> usize {
    (1..marker.len().min(text.len() + 1)).rev()
        .find(|&n| text.is_char_boundary(text.len() - n) && text.ends_with(&marker[..n]))
        .unwrap_or(0)
}

fn xml_char(ch: char) -> bool {
    matches!(ch as u32, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

/// URL 中没有分号的 &copy=1 等片段按上游行为保留.
fn entity(text: &str) -> Result<Option<(usize, String)>, String> {
    const NAMED: [(&str, &str); 5] = [("&lt;", "<"), ("&gt;", ">"), ("&amp;", "&"), ("&quot;", "\""), ("&apos;", "'")];
    for (encoded, decoded) in NAMED {
        if text.starts_with(encoded) { return Ok(Some((encoded.len(), decoded.into()))); }
    }
    if text.starts_with("&#") {
        if let Some(end) = text.find(';') {
            let token = &text[2..end];
            let value = if let Some(hex) = token.strip_prefix('x').or_else(|| token.strip_prefix('X')) {
                u32::from_str_radix(hex, 16)
            } else { token.parse::<u32>() };
            let ch = value.ok().and_then(char::from_u32).filter(|c| xml_char(*c))
                .ok_or("invalid XML numeric entity")?;
            return Ok(Some((end + 1, ch.to_string())));
        }
        let tail = &text[2..];
        let numeric = if let Some(hex) = tail.strip_prefix('x').or_else(|| tail.strip_prefix('X')) {
            hex.chars().all(|c| c.is_ascii_hexdigit())
        } else { tail.chars().all(|c| c.is_ascii_digit()) };
        if numeric && tail.len() <= 10 { return Ok(None); }
        return Err("invalid XML numeric entity".into());
    }
    if NAMED.iter().any(|(marker, _)| strict_prefix(text, marker)) { return Ok(None); }
    Ok(Some((1, "&".into())))
}

fn tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    for (i, ch) in text.char_indices().skip(1) {
        if let Some(q) = quote {
            if ch == q { quote = None; }
        } else if ch == '\'' || ch == '"' { quote = Some(ch); }
        else if ch == '>' { return Some(i); }
    }
    None
}

fn name_start(ch: char) -> bool { ch == '_' || ch == ':' || ch.is_alphabetic() }
fn name_char(ch: char) -> bool { name_start(ch) || ch.is_ascii_digit() || ch == '-' || ch == '.' }

/// 仅处理工具协议所需的元素, 但接受合法的引号属性和空元素.
fn parse_tag(raw: &str) -> Result<(String, bool, bool), String> {
    let closing = raw.starts_with('/');
    let raw = if closing { &raw[1..] } else { raw };
    let empty = !closing && raw.ends_with('/');
    let raw = if empty { &raw[..raw.len() - 1] } else { raw };
    let end = raw.find(|c: char| !name_char(c)).unwrap_or(raw.len());
    let name = &raw[..end];
    if !name.chars().next().is_some_and(name_start) { return Err("invalid XML tag name".into()); }
    let mut tail = &raw[end..];
    let mut attributes = Vec::new();
    while !tail.is_empty() {
        if !tail.starts_with(char::is_whitespace) { return Err("invalid XML tag syntax".into()); }
        tail = tail.trim_start();
        if tail.is_empty() { break; }
        if closing { return Err("attributes on XML closing tag".into()); }
        let n = tail.find(|c: char| !name_char(c)).unwrap_or(tail.len());
        let attr = &tail[..n];
        if !attr.chars().next().is_some_and(name_start) || attributes.contains(&attr) {
            return Err("invalid or duplicate XML attribute".into());
        }
        attributes.push(attr);
        tail = tail[n..].trim_start();
        tail = tail.strip_prefix('=').ok_or("missing XML attribute equals sign")?.trim_start();
        let quote = tail.chars().next().ok_or("missing XML attribute value")?;
        if quote != '\'' && quote != '"' { return Err("unquoted XML attribute".into()); }
        tail = &tail[1..];
        let end = tail.find(quote).ok_or("unclosed XML attribute")?;
        if tail[..end].contains('<') || !tail[..end].chars().all(xml_char) {
            return Err("invalid XML attribute value".into());
        }
        tail = &tail[end + 1..];
    }
    Ok((name.into(), closing, empty))
}

fn call_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("call_{time:032x}{:016x}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// 保留原始 think 内容, 仅在 think 外识别第一个工具触发标记.
pub fn visible_content(content: &str, trigger: &str) -> String {
    let mut parser = StreamParser::new(trigger);
    let events = parser.feed(content);
    let mut visible = String::new();
    for event in events {
        if let StreamEvent::Content(text) = event { visible.push_str(&text); }
    }
    if parser.phase == Phase::Content { visible.push_str(&parser.buffer); }
    visible
}

/// 完整解析采用与流解析相同的校验和实体语义, 输出 OpenAI 工具调用.
pub fn parse_calls(content: &str, trigger: &str) -> Result<Vec<Value>, String> {
    let mut parser = StreamParser::new(trigger);
    let mut events = parser.feed(content);
    events.extend(parser.finish()?);
    let mut calls: Vec<Value> = Vec::new();
    for event in events {
        let StreamEvent::ToolDelta(delta) = event else { continue; };
        let index = delta["index"].as_u64().ok_or("missing tool index")? as usize;
        if delta.get("id").is_some() {
            calls.push(json!({"id": delta["id"], "type": "function", "function": {
                "name": delta["function"]["name"], "arguments": ""
            }}));
        }
        let chunk = delta["function"]["arguments"].as_str().unwrap_or("");
        let call = calls.get_mut(index).ok_or("invalid tool delta sequence")?;
        let previous = call["function"]["arguments"].as_str().unwrap_or("");
        call["function"]["arguments"] = Value::String(format!("{previous}{chunk}"));
    }
    for call in &mut calls {
        let args: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap_or(""))
            .map_err(|e| format!("invalid tool arguments: {e}"))?;
        call["function"]["arguments"] = Value::String(args.to_string());
    }
    Ok(calls)
}
