//! 请求提示词协议转换. model 和 stream 以及请求发送由调用方处理.
//! 参数使用 jsonschema 0.33 校验; 外部引用被拒绝, 不进行网络或文件读取.

use crate::config::Config;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// 是否需要解析本轮返回的工具调用. 历史消息预处理始终由 prepare 执行.
/// 与上游一致, none 仍注入禁止工具的指令并解析可能违规的模型输出.
pub fn should_transform(body: &Value, config: &Config) -> bool {
    config.features.enable_function_calling
        && body
            .get("tools")
            .filter(|v| !v.is_null())
            .or_else(|| body.get("functions"))
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty())
}

pub fn prepare(body: &Value, config: &Config, trigger: &str) -> Result<Value, String> {
    let mut output = body
        .as_object()
        .cloned()
        .ok_or("Request body must be an object")?;
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("messages must be a non-empty array")?;
    if messages.is_empty() {
        return Err("messages must be a non-empty array".into());
    }
    let mut processed = preprocess_messages(messages, config, trigger)?;
    let tools = request_tools(body)?;
    if config.features.enable_function_calling && !tools.is_empty() {
        if trigger.trim().is_empty() {
            return Err("Function call trigger cannot be empty".into());
        }
        let tools_list = describe_tools(&tools)?;
        let mut prompt = match config
            .features
            .prompt_template
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            Some(template) => substitute(
                template,
                &[("{tools_list}", &tools_list), ("{trigger_signal}", trigger)],
            ),
            None => default_prompt(trigger, &tools_list),
        };
        let choice = body
            .get("tool_choice")
            .filter(|v| !v.is_null())
            .or_else(|| body.get("function_call").filter(|v| !v.is_null()));
        prompt.push_str(&choice_prompt(choice, &tools)?);
        if body.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false) {
            prompt.push_str("\n\nYou may call at most one tool in this response.");
        }
        processed.insert(0, json!({"role": "system", "content": prompt}));
    }
    output.insert("messages".into(), Value::Array(processed));
    for key in [
        "tools",
        "tool_choice",
        "functions",
        "function_call",
        "parallel_tool_calls",
    ] {
        output.remove(key);
    }
    Ok(Value::Object(output))
}

fn request_tools(body: &Value) -> Result<Vec<Value>, String> {
    if let Some(tools) = body.get("tools").filter(|v| !v.is_null()) {
        return tools
            .as_array()
            .cloned()
            .ok_or_else(|| "tools must be an array".into());
    }
    match body.get("functions").filter(|v| !v.is_null()) {
        Some(functions) => Ok(functions
            .as_array()
            .ok_or("functions must be an array")?
            .iter()
            .map(|function| json!({"type": "function", "function": function}))
            .collect()),
        None => Ok(Vec::new()),
    }
}

fn function_info(tool: &Value) -> Result<&Map<String, Value>, String> {
    if tool.get("type").and_then(Value::as_str) != Some("function") {
        return Err("Only function tools are supported".into());
    }
    let function = tool
        .get("function")
        .and_then(Value::as_object)
        .ok_or("tool.function must be an object")?;
    if function
        .get("name")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        return Err("Tool name must be a non-empty string".into());
    }
    Ok(function)
}

fn describe_tools(tools: &[Value]) -> Result<String, String> {
    let mut descriptions = Vec::new();
    for (index, tool) in tools.iter().enumerate() {
        let function = function_info(tool)?;
        let name = function["name"].as_str().unwrap();
        let schema = function
            .get("parameters")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !schema.is_object() && !schema.is_boolean() {
            return Err(format!(
                "Tool '{name}': parameters must be a JSON Schema object or boolean"
            ));
        }
        if let Some(props) = schema.get("properties").filter(|v| !v.is_null()) {
            if !props.is_object() {
                return Err(format!("Tool '{name}': properties must be an object"));
            }
        }
        if let Some(required) = schema.get("required").filter(|v| !v.is_null()) {
            let required = required
                .as_array()
                .ok_or_else(|| format!("Tool '{name}': required must be a list"))?;
            for key in required {
                let key = key
                    .as_str()
                    .ok_or_else(|| format!("Tool '{name}': required entries must be strings"))?;
                if schema.get("properties").and_then(|p| p.get(key)).is_none() {
                    return Err(format!(
                        "Tool '{name}': required parameter '{key}' is not defined in properties"
                    ));
                }
            }
        }
        reject_external_references(&schema)?;
        jsonschema::validator_for(&schema)
            .map_err(|error| format!("Tool '{name}': invalid JSON Schema: {error}"))?;
        // 完整 Schema 保留嵌套约束, 枚举, 默认值和示例, 不截断深层参数.
        descriptions.push(format!(
            "{}. <tool name=\"{}\">\nDescription: {}\nParameters (JSON Schema):\n{}\n</tool>",
            index + 1,
            xml_escape(name),
            function
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("None"),
            serde_json::to_string_pretty(&schema).map_err(|e| e.to_string())?,
        ));
    }
    Ok(descriptions.join("\n\n"))
}

fn default_prompt(trigger: &str, tools: &str) -> String {
    format!(
        r#"You have access to the following available tools to help solve problems:

{tools}

IMPORTANT CONTEXT NOTES:
1. You can call MULTIPLE tools in a single response if needed, subject to the user's later constraints and tool choice instructions.
2. Review the conversation history and existing <tool_result>...</tool_result> blocks to avoid unnecessary duplicate calls.
3. This is the ONLY format you can use for tool calls.

When starting tool calls, begin on a new line with exactly this trigger signal on its own line:
{trigger}
Immediately follow it with one <function_calls> XML block. Output the trigger only once, even for multiple calls. Include one <function_call> child for each call. Do not add any text after </function_calls>. Do not put explanations between the trigger and the XML block.

STRICT ARGUMENT KEY RULES:
- Use tool names and parameter keys EXACTLY as defined, including case and punctuation.
- Preserve leading hyphens, such as "-i" and "-C". Never rename them to "i" or "C".
- <tool> must contain the exact name of an available tool.
- <args_json> must contain a single valid JSON object with all required arguments and no forbidden additional properties.
- Use CDATA to preserve JSON with XML-sensitive characters. Split any literal ]]> inside CDATA as ]]]]><![CDATA[>.
- Follow the complete parameter JSON Schema, including nested properties, arrays, required fields, enums, and constraints.

Protocol example (replace tool_name and arguments with an available tool and its actual parameters):
{trigger}
<function_calls>
<function_call>
<tool>tool_name</tool>
<args_json><![CDATA[{{"-i": true, "path": "."}}]]></args_json>
</function_call>
</function_calls>

For multiple calls, add more <function_call> children inside the SAME <function_calls> wrapper. Do not use separate wrappers, JSON-only calls, or <args> parameter tags.
"#
    )
}

fn choice_prompt(choice: Option<&Value>, tools: &[Value]) -> Result<String, String> {
    let Some(choice) = choice else {
        return Ok(String::new());
    };
    if let Some(choice) = choice.as_str() {
        return Ok(match choice {
            "none" => "\n\nIMPORTANT: You are prohibited from using any tools in this round. Respond like a normal chat assistant and answer the user's question directly.".into(),
            "required" => "\n\nIMPORTANT: You MUST call at least one tool in this response. Do not respond without using tools.".into(),
            // 未知字符串与上游一致, 使用自动选择.
            _ => String::new(),
        });
    }
    let choice = choice
        .as_object()
        .ok_or("tool_choice must be a string or object")?;
    // 同时兼容旧 function_call: {"name": "..."}.
    let function = match choice.get("function") {
        Some(value) => value
            .as_object()
            .ok_or("tool_choice.function must be an object")?,
        None if choice.contains_key("name") => choice,
        None => return Err("tool_choice.function must be an object".into()),
    };
    let name = function
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or("tool_choice.function.name must be a non-empty string")?;
    if !tools
        .iter()
        .any(|tool| tool.pointer("/function/name").and_then(Value::as_str) == Some(name))
    {
        return Err(format!(
            "tool_choice specifies tool '{name}' which is not in the tools list"
        ));
    }
    Ok(format!("\n\nIMPORTANT: In this round, you must use ONLY the tool named `{name}`. Generate the necessary parameters and output in the specified XML format."))
}

fn parse_arguments(arguments: Option<&Value>, context: &str) -> Result<Value, String> {
    let parsed = match arguments {
        None => json!({}),
        Some(Value::String(text)) => {
            serde_json::from_str(if text.is_empty() { "{}" } else { text })
                .map_err(|e| format!("{context}: invalid JSON arguments: {e}"))?
        }
        Some(value) => value.clone(),
    };
    if !parsed.is_object() {
        return Err(format!("{context}: arguments must be a JSON object"));
    }
    Ok(parsed)
}

fn history_calls(message: &Value) -> Result<Vec<Value>, String> {
    let mut calls = match message.get("tool_calls").filter(|v| !v.is_null()) {
        Some(calls) => calls
            .as_array()
            .cloned()
            .ok_or("assistant.tool_calls must be an array")?,
        None => Vec::new(),
    };
    if let Some(function) = message.get("function_call").filter(|v| !v.is_null()) {
        calls.push(json!({"type": "function", "function": function}));
    }
    Ok(calls)
}

fn preprocess_messages(
    messages: &[Value],
    config: &Config,
    trigger: &str,
) -> Result<Vec<Value>, String> {
    let mut index: HashMap<String, (String, String)> = HashMap::new();
    let mut legacy_index: HashMap<String, String> = HashMap::new();
    // 与上游一致, 从本次完整历史构建索引, 不使用服务端会话状态.
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        for call in history_calls(message)? {
            let function = call
                .get("function")
                .and_then(Value::as_object)
                .ok_or("assistant tool call function must be an object")?;
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or("assistant tool call name must be a non-empty string")?;
            let args = parse_arguments(function.get("arguments"), name)?;
            let raw = function
                .get("arguments")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| args.to_string());
            if let Some(id) = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                index.insert(id.into(), (name.into(), raw.clone()));
            }
            legacy_index.insert(name.into(), raw);
        }
    }
    let mut output = Vec::with_capacity(messages.len() + 1);
    for (position, message) in messages.iter().enumerate() {
        let mut message = message
            .as_object()
            .cloned()
            .ok_or_else(|| format!("Message {position} must be an object"))?;
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("Message {position} missing role"))?
            .to_owned();
        match role.as_str() {
            "tool" | "function" => {
                let (name, arguments) = if role == "tool" {
                    let id = message
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or("Tool message missing tool_call_id")?;
                    index.get(id).cloned().ok_or_else(|| format!(
                        "tool_call_id={id} not found in conversation history. Ensure the assistant message with this tool_call is included in the messages array."
                    ))?
                } else {
                    let name = message
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or("Function message missing name")?;
                    let args = legacy_index.get(name).ok_or_else(|| {
                        format!("Function '{name}' not found in conversation history")
                    })?;
                    (name.to_owned(), args.clone())
                };
                let content = message
                    .get("content")
                    .filter(|v| !v.is_null())
                    .ok_or("Tool message missing content")?
                    .clone();
                let prefix = format!("Tool execution result:\n- Tool name: {name}\n- Tool arguments: {arguments}\n- Execution result:\n<tool_result>\n");
                let formatted = if let Some(parts) = content.as_array() {
                    let mut wrapped = vec![json!({"type": "text", "text": prefix})];
                    wrapped.extend(parts.iter().cloned());
                    wrapped.push(json!({"type": "text", "text": "\n</tool_result>"}));
                    Value::Array(wrapped)
                } else {
                    let text = content
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| content.to_string());
                    Value::String(format!("{prefix}{text}\n</tool_result>"))
                };
                message.insert("role".into(), json!("user"));
                message.insert("content".into(), formatted);
                message.remove("tool_call_id");
            }
            "assistant" => {
                let calls = history_calls(&Value::Object(message.clone()))?;
                if !calls.is_empty() {
                    if trigger.trim().is_empty() {
                        return Err("Function call trigger cannot be empty".into());
                    }
                    let mut blocks = Vec::new();
                    for call in calls {
                        let function = call
                            .get("function")
                            .and_then(Value::as_object)
                            .ok_or("assistant tool call function must be an object")?;
                        let name = function
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .ok_or("assistant tool call name must be a non-empty string")?;
                        let arguments = parse_arguments(function.get("arguments"), name)?;
                        let payload = arguments.to_string().replace("]]>", "]]]]><![CDATA[>");
                        blocks.push(format!("<function_call>\n<tool>{}</tool>\n<args_json><![CDATA[{payload}]]></args_json>\n</function_call>", xml_escape(name)));
                    }
                    let xml = format!(
                        "{trigger}\n<function_calls>\n{}\n</function_calls>",
                        blocks.join("\n")
                    );
                    append_text(&mut message, &xml)?;
                }
            }
            "developer" if config.features.convert_developer_to_system => {
                message.insert("role".into(), json!("system"));
            }
            // 上游只记录无效角色, 不因额外角色拒绝请求.
            _ => {}
        }
        message.remove("tool_calls");
        message.remove("function_call");
        output.push(Value::Object(message));
    }
    Ok(output)
}

fn append_text(message: &mut Map<String, Value>, text: &str) -> Result<(), String> {
    let content = message.entry("content".to_owned()).or_insert(Value::Null);
    match content {
        Value::Null => *content = json!(text),
        Value::String(existing) => {
            if !existing.is_empty() {
                existing.push('\n');
            }
            existing.push_str(text);
        }
        Value::Array(parts) => parts.push(json!({"type": "text", "text": text})),
        _ => return Err("Message content must be a string, array, or null".into()),
    }
    Ok(())
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// 支持解析器的 {name,args} 和 OpenAI {function:{name,arguments}} 格式.
pub fn validate_calls(calls: &[Value], tools: &[Value]) -> Result<(), String> {
    for (index, call) in calls.iter().enumerate() {
        let function = call.get("function").unwrap_or(call);
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Tool call #{}: missing tool name", index + 1))?;
        let tool = tools
            .iter()
            .find(|tool| {
                tool.get("function")
                    .unwrap_or(tool)
                    .get("name")
                    .and_then(Value::as_str)
                    == Some(name)
            })
            .ok_or_else(|| format!("Tool call #{}: unknown tool '{name}'", index + 1))?;
        let context = format!("Tool call #{} '{name}'", index + 1);
        let arguments = function
            .get("args")
            .or_else(|| function.get("arguments"))
            .ok_or_else(|| format!("{context}: missing arguments"))?;
        let arguments = parse_arguments(Some(arguments), &context)?;
        let schema = tool
            .get("function")
            .unwrap_or(tool)
            .get("parameters")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!({}));
        reject_external_references(&schema).map_err(|e| format!("{context}: {e}"))?;
        let validator = jsonschema::validator_for(&schema)
            .map_err(|e| format!("{context}: invalid JSON Schema: {e}"))?;
        let errors: Vec<_> = validator
            .iter_errors(&arguments)
            .take(6)
            .map(|e| format!("{}: {e}", e.instance_path))
            .collect();
        if !errors.is_empty() {
            return Err(format!(
                "{context}: schema validation failed: {}",
                errors.join("; ")
            ));
        }
    }
    Ok(())
}

// 只访问 Schema 位置, 避免把 const/examples 中的普通 $ref 数据误认成引用.
fn reject_external_references(schema: &Value) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    for key in ["$ref", "$dynamicRef", "$recursiveRef"] {
        if let Some(reference) = schema.get(key) {
            let reference = reference
                .as_str()
                .ok_or_else(|| format!("{key} must be a string"))?;
            if !reference.starts_with('#') {
                return Err(format!(
                    "External JSON Schema references are disabled: {reference}"
                ));
            }
        }
    }
    for key in [
        "$defs",
        "definitions",
        "properties",
        "patternProperties",
        "dependentSchemas",
    ] {
        if let Some(children) = schema.get(key).and_then(Value::as_object) {
            for child in children.values() {
                reject_external_references(child)?;
            }
        }
    }
    for key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
        if let Some(children) = schema.get(key).and_then(Value::as_array) {
            for child in children {
                reject_external_references(child)?;
            }
        }
    }
    for key in [
        "items",
        "additionalItems",
        "additionalProperties",
        "unevaluatedItems",
        "unevaluatedProperties",
        "contains",
        "not",
        "if",
        "then",
        "else",
        "propertyNames",
        "contentSchema",
    ] {
        if let Some(child) = schema.get(key) {
            if let Some(children) = child.as_array() {
                for child in children {
                    reject_external_references(child)?;
                }
            } else {
                reject_external_references(child)?;
            }
        }
    }
    if let Some(dependencies) = schema.get("dependencies").and_then(Value::as_object) {
        for child in dependencies.values().filter(|v| v.is_object()) {
            reject_external_references(child)?;
        }
    }
    Ok(())
}

pub fn retry_prompt(original: &str, error: &str, config: &Config) -> String {
    if let Some(template) = config
        .features
        .fc_error_retry_prompt_template
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        return substitute(
            template,
            &[
                ("{original_response}", original),
                ("{error_details}", error),
            ],
        );
    }
    format!("Your previous response attempted to make a function call but the format was invalid or could not be parsed.\n\n**Your original response:**\n```\n{original}\n```\n\n**Error details:**\n{error}\n\n**Instructions:**\nPlease retry and output the function call in the correct XML format. Remember:\n1. Start with the trigger signal on its own line\n2. Immediately follow with the <function_calls> XML block\n3. Use <tool> with the exact tool name and <args_json><![CDATA[{{...}}]]></args_json> with valid JSON object parameters\n4. Do not add any text after </function_calls>\n\nPlease provide the corrected function call now. DO NOT OUTPUT ANYTHING ELSE.")
}

// 单遍替换仅处理模板本身, 保留插入内容中的占位符和 JSON 大括号.
fn substitute(template: &str, replacements: &[(&str, &str)]) -> String {
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    while !rest.is_empty() {
        let next = replacements
            .iter()
            .filter_map(|(token, replacement)| {
                rest.find(token)
                    .map(|offset| (offset, *token, *replacement))
            })
            .min_by_key(|(offset, _, _)| *offset);
        match next {
            Some((offset, token, replacement)) => {
                output.push_str(&rest[..offset]);
                output.push_str(replacement);
                rest = &rest[offset + token.len()..];
            }
            None => {
                output.push_str(rest);
                break;
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ClientAuthentication, Features, Server};

    const TRIGGER: &str = "<Function_Test_Start/>";

    fn config() -> Config {
        Config {
            server: Server::default(),
            upstream_services: Vec::new(),
            client_authentication: ClientAuthentication {
                allowed_keys: vec!["client".into()],
            },
            features: Features::default(),
        }
    }

    fn tool() -> Value {
        json!({"type": "function", "function": {
            "name": "Grep", "description": "Search files",
            "parameters": {
                "type": "object",
                "properties": {
                    "-i": {"type": "boolean"},
                    "path": {"type": "string", "minLength": 1},
                    "options": {"type": "object", "properties": {
                        "limit": {"type": "integer", "minimum": 1, "maximum": 10}
                    }, "required": ["limit"], "additionalProperties": false}
                }, "required": ["path"], "additionalProperties": false
            }
        }})
    }

    fn request() -> Value {
        json!({"model": "unchanged", "stream": true, "temperature": 0.2,
            "metadata": {"tag": "keep"}, "tools": [tool()],
            "messages": [{"role": "user", "content": "Search"}]})
    }

    #[test]
    fn prompt_contains_protocol_and_full_schema_and_preserves_request_fields() {
        let body = request();
        let prepared = prepare(&body, &config(), TRIGGER).unwrap();
        let prompt = prepared["messages"][0]["content"].as_str().unwrap();
        for part in [
            TRIGGER,
            "<function_calls>",
            "<function_call>",
            "<tool>",
            "<args_json><![CDATA[",
            "</args_json>",
            "</function_call>",
            "</function_calls>",
            "\"-i\"",
            "\"limit\"",
            "\"maximum\"",
            "\"additionalProperties\"",
        ] {
            assert!(prompt.contains(part), "missing {part}");
        }
        for key in ["model", "stream", "temperature", "metadata"] {
            assert_eq!(prepared[key], body[key]);
        }
        assert!(prepared.get("tools").is_none());
        assert_eq!(body["tools"][0], tool());
    }

    #[test]
    fn tool_choices_none_required_named_and_parallel_limit() {
        for (choice, expected) in [
            (json!("none"), "prohibited from using any tools"),
            (json!("required"), "MUST call at least one tool"),
            (
                json!({"type": "function", "function": {"name": "Grep"}}),
                "ONLY the tool named `Grep`",
            ),
        ] {
            let mut body = request();
            body["tool_choice"] = choice;
            body["parallel_tool_calls"] = json!(false);
            assert!(should_transform(&body, &config()));
            let prepared = prepare(&body, &config(), TRIGGER).unwrap();
            let prompt = prepared["messages"][0]["content"].as_str().unwrap();
            assert!(prompt.contains(expected));
            assert!(prompt.contains("at most one tool"));
            assert!(prepared.get("tool_choice").is_none());
            assert!(prepared.get("parallel_tool_calls").is_none());
        }
        let mut body = request();
        body["tool_choice"] = json!({"type": "function", "function": {"name": "missing"}});
        assert!(prepare(&body, &config(), TRIGGER)
            .unwrap_err()
            .contains("not in the tools list"));
        body["tool_choice"] = json!({"type": "function", "function": {"name": ""}});
        assert!(prepare(&body, &config(), TRIGGER).is_err());
    }

    #[test]
    fn assistant_calls_use_one_wrapper_and_split_cdata_and_escape_names() {
        let body = json!({"messages": [{"role": "assistant", "content": "Keep text",
        "reasoning_content": "Keep reasoning", "tool_calls": [
            {"id": "one", "function": {"name": "A&B", "arguments": {"value": "]]><tag>"}}},
            {"id": "two", "function": {"name": "other", "arguments": "{}"}}
        ]}]});
        let prepared = prepare(&body, &config(), TRIGGER).unwrap();
        let message = &prepared["messages"][0];
        let text = message["content"].as_str().unwrap();
        assert!(text.starts_with("Keep text\n"));
        assert_eq!(text.matches(TRIGGER).count(), 1);
        assert_eq!(text.matches("<function_calls>").count(), 1);
        assert_eq!(text.matches("<function_call>").count(), 2);
        assert!(text.contains("<tool>A&amp;B</tool>"));
        assert!(text.contains("]]]]><![CDATA[>"));
        assert_eq!(message["reasoning_content"], "Keep reasoning");
        assert!(message.get("tool_calls").is_none());
    }

    #[test]
    fn tool_results_recover_name_and_arguments_by_id_and_accept_empty_content() {
        let body = json!({"messages": [
            {"role": "assistant", "tool_calls": [
                {"id": "first", "function": {"name": "Grep", "arguments": "{\"path\":\".\"}"}},
                {"id": "second", "function": {"name": "Read", "arguments": {"file": "x"}}}
            ]},
            {"role": "tool", "tool_call_id": "second", "content": "", "custom": 42},
            {"role": "tool", "tool_call_id": "first", "content": "found"}
        ]});
        let prepared = prepare(&body, &config(), TRIGGER).unwrap();
        let result = &prepared["messages"][1];
        assert_eq!(result["role"], "user");
        assert_eq!(result["custom"], 42);
        assert!(result.get("tool_call_id").is_none());
        let text = result["content"].as_str().unwrap();
        assert!(text.contains("Tool name: Read"));
        assert!(text.contains("\"file\":\"x\""));
        assert!(text.contains("<tool_result>\n\n</tool_result>"));
        assert!(prepared["messages"][2]["content"]
            .as_str()
            .unwrap()
            .contains("Tool name: Grep"));
    }

    #[test]
    fn rejects_orphan_results_missing_content_and_non_object_history_arguments() {
        for message in [
            json!({"role": "tool", "content": "x"}),
            json!({"role": "tool", "tool_call_id": "missing", "content": "x"}),
            json!({"role": "assistant", "tool_calls": [{"function": {"name": "Grep", "arguments": "[]"}}]}),
            json!({"role": "assistant", "tool_calls": [{"function": {"name": "Grep", "arguments": "{"}}]}),
        ] {
            assert!(prepare(&json!({"messages": [message]}), &config(), TRIGGER).is_err());
        }
        let body = json!({"messages": [
            {"role": "assistant", "tool_calls": [{"id": "one", "function": {"name": "Grep", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "one", "content": null}
        ]});
        assert!(prepare(&body, &config(), TRIGGER)
            .unwrap_err()
            .contains("missing content"));
    }

    #[test]
    fn multimodal_parts_survive_all_message_conversions() {
        let image = json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,abc"}});
        let body = json!({"messages": [
            {"role": "developer", "content": [{"type": "text", "text": "Instructions"}, image.clone()], "custom": true},
            {"role": "user", "content": [image.clone()]},
            {"role": "assistant", "content": [image.clone()], "tool_calls": [
                {"id": "one", "function": {"name": "Grep", "arguments": {}}}
            ]},
            {"role": "tool", "tool_call_id": "one", "content": [image.clone()]}
        ]});
        let prepared = prepare(&body, &config(), TRIGGER).unwrap();
        assert_eq!(prepared["messages"][0]["role"], "system");
        assert_eq!(
            prepared["messages"][0]["content"],
            body["messages"][0]["content"]
        );
        assert_eq!(prepared["messages"][0]["custom"], true);
        assert_eq!(prepared["messages"][1], body["messages"][1]);
        assert_eq!(prepared["messages"][2]["content"][0], image);
        assert!(prepared["messages"][2]["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains(TRIGGER));
        assert_eq!(prepared["messages"][3]["content"][1], image);
        let mut settings = config();
        settings.features.convert_developer_to_system = false;
        assert_eq!(
            prepare(&body, &settings, TRIGGER).unwrap()["messages"][0]["role"],
            "developer"
        );
    }

    #[test]
    fn legacy_functions_choice_and_history_are_normalized() {
        let body = json!({"functions": [tool()["function"].clone()], "tools": null,
        "function_call": {"name": "Grep"}, "messages": [
            {"role": "assistant", "function_call": {"name": "Grep", "arguments": "{\"path\":\".\"}"}},
            {"role": "function", "name": "Grep", "content": "done"}
        ]});
        assert!(should_transform(&body, &config()));
        let prepared = prepare(&body, &config(), TRIGGER).unwrap();
        assert!(prepared["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("ONLY the tool named `Grep`"));
        assert!(prepared["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("<tool>Grep</tool>"));
        assert_eq!(prepared["messages"][2]["role"], "user");
        assert!(prepared.get("functions").is_none());
        assert!(prepared.get("function_call").is_none());
    }

    #[test]
    fn disabled_feature_strips_tool_fields_but_preprocesses_developer() {
        let mut settings = config();
        settings.features.enable_function_calling = false;
        let mut body = request();
        body["messages"][0]["role"] = json!("developer");
        body["tool_choice"] = json!("required");
        assert!(!should_transform(&body, &settings));
        let prepared = prepare(&body, &settings, TRIGGER).unwrap();
        assert_eq!(prepared["messages"].as_array().unwrap().len(), 1);
        assert_eq!(prepared["messages"][0]["role"], "system");
        assert!(prepared.get("tools").is_none());
        assert!(prepared.get("tool_choice").is_none());
        assert!(!should_transform(&json!({"messages": [{}]}), &config()));
    }

    #[test]
    fn invalid_messages_and_invalid_schema_fail_before_forwarding() {
        for body in [
            json!(null),
            json!({}),
            json!({"messages": null}),
            json!({"messages": []}),
            json!({"messages": "x"}),
            json!({"messages": [null]}),
            json!({"messages": [{"content": "no role"}]}),
        ] {
            assert!(prepare(&body, &config(), TRIGGER).is_err(), "{body}");
        }
        let mut body = request();
        body["tools"][0]["function"]["parameters"]["required"] = json!(["missing"]);
        assert!(prepare(&body, &config(), TRIGGER)
            .unwrap_err()
            .contains("not defined in properties"));
        body["tools"][0]["function"]["parameters"]["required"] = json!([true]);
        assert!(prepare(&body, &config(), TRIGGER).is_err());
    }

    #[test]
    fn schema_validation_covers_nested_numeric_and_exact_parameter_names() {
        let tools = vec![tool()];
        let valid =
            json!({"name": "Grep", "args": {"path": ".", "-i": true, "options": {"limit": 2}}});
        assert!(validate_calls(&[valid], &tools).is_ok());
        assert!(validate_calls(
            &[json!({"function": {"name": "Grep", "arguments": "{\"path\":\".\"}"}})],
            &tools
        )
        .is_ok());
        for args in [
            json!({}),
            json!({"path": ""}),
            json!({"path": ".", "i": true}),
            json!({"path": ".", "-i": "true"}),
            json!({"path": ".", "options": {"limit": 11}}),
            json!({"path": ".", "options": {"limit": 1.5}}),
            json!([]),
        ] {
            assert!(validate_calls(&[json!({"name": "Grep", "args": args})], &tools).is_err());
        }
        assert!(
            validate_calls(&[json!({"name": "missing", "args": {}})], &tools)
                .unwrap_err()
                .contains("unknown tool")
        );
        assert!(validate_calls(&[json!({"name": "Grep"})], &tools).is_err());
    }

    #[test]
    fn schema_local_refs_combinators_patterns_and_arrays_are_validated() {
        let tools = vec![
            json!({"type": "function", "function": {"name": "test", "parameters": {
                "$defs": {"word": {"type": "string", "pattern": "^[a-z]+$", "minLength": 2}},
                "type": "object", "properties": {
                    "words": {"type": "array", "items": {"$ref": "#/$defs/word"}, "minItems": 1, "uniqueItems": true},
                    "mode": {"oneOf": [{"const": "fast"}, {"const": "slow"}]}
                }, "required": ["words", "mode"], "additionalProperties": false
            }}}),
        ];
        let validate = |args| validate_calls(&[json!({"name": "test", "args": args})], &tools);
        assert!(validate(json!({"words": ["abc"], "mode": "fast"})).is_ok());
        for args in [
            json!({"words": [], "mode": "fast"}),
            json!({"words": ["abc", "abc"], "mode": "fast"}),
            json!({"words": ["ABC"], "mode": "fast"}),
            json!({"words": ["abc"], "mode": "other"}),
        ] {
            assert!(validate(args).is_err());
        }
    }

    #[test]
    fn external_schema_refs_are_rejected_but_ref_shaped_data_is_allowed() {
        for reference in [
            "https://example.com/schema.json",
            "file:///tmp/schema.json",
            "other.json",
            "//example.com/schema",
        ] {
            let mut body = request();
            body["tools"][0]["function"]["parameters"] = json!({"$ref": reference});
            assert!(prepare(&body, &config(), TRIGGER)
                .unwrap_err()
                .contains("External JSON Schema references are disabled"));
            assert!(validate_calls(
                &[json!({"name": "Grep", "args": {}})],
                body["tools"].as_array().unwrap()
            )
            .is_err());
        }
        assert!(reject_external_references(
            &json!({"properties": {"x": {"anyOf": [{"$ref": "remote.json"}]}}})
        )
        .is_err());
        assert!(
            reject_external_references(&json!({"const": {"$ref": "ordinary-data"},
            "examples": [{"$ref": "ordinary-data"}]}))
            .is_ok()
        );
    }

    #[test]
    fn custom_templates_preserve_inserted_tokens_and_json_braces() {
        let mut settings = config();
        settings.features.prompt_template =
            Some("Tools: {tools_list}\nSignal: {trigger_signal}\nJSON: {\"key\": 1}".into());
        let mut body = request();
        body["tools"][0]["function"]["description"] = json!("Literal {trigger_signal}");
        let prepared = prepare(&body, &settings, TRIGGER).unwrap();
        let prompt = prepared["messages"][0]["content"].as_str().unwrap();
        assert!(prompt.contains("Literal {trigger_signal}"));
        assert!(prompt.contains(&format!("Signal: {TRIGGER}")));
        assert!(prompt.contains("JSON: {\"key\": 1}"));
        settings.features.fc_error_retry_prompt_template =
            Some("{original_response}|{error_details}".into());
        assert_eq!(
            retry_prompt("literal {error_details}", "invalid JSON", &settings),
            "literal {error_details}|invalid JSON"
        );
        let default = retry_prompt("original", "missing path", &config());
        assert!(default.contains("original"));
        assert!(default.contains("missing path"));
        assert!(default.contains("<function_calls>"));
        assert!(default.contains("CDATA"));
    }
}
