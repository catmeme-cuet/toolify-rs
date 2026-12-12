// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::{json, Value};
use tiktoken_rs::CoreBPE;

// 复用编码器, 避免每次请求重新加载 BPE 词表.
pub struct TokenCounter {
    modern: CoreBPE,
    classic: CoreBPE,
}
impl TokenCounter {
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            modern: tiktoken_rs::o200k_base()?,
            classic: tiktoken_rs::cl100k_base()?,
        })
    }
    fn count(&self, text: &str, model: &str) -> usize {
        let encoder = if model.starts_with("gpt-3.5")
            || model.starts_with("gpt-35")
            || model.starts_with("gpt-4-")
            || model == "gpt-4"
        {
            &self.classic
        } else {
            &self.modern
        };
        encoder.encode_ordinary(text).len()
    }
    // 优先保留上游 usage; 缺失项使用文本 BPE 估算, 图片和私有模型分词不保证精确.
    pub fn fill_usage(&self, response: &mut Value, messages: &Value, model: &str) {
        let mut prompt = 3;
        if let Some(messages) = messages.as_array() {
            for message in messages {
                prompt += if model.starts_with("gpt-3.5") || model.starts_with("gpt-35") {
                    4
                } else {
                    3
                };
                if let Some(fields) = message.as_object() {
                    for (name, value) in fields {
                        if name == "role" {
                            continue;
                        }
                        if let Some(text) = value.as_str() {
                            prompt += self.count(text, model);
                        } else if name == "content" {
                            if let Some(parts) = value.as_array() {
                                for part in parts {
                                    if part["type"] == "text" {
                                        prompt +=
                                            self.count(part["text"].as_str().unwrap_or(""), model);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let mut completion = 0;
        if let Some(choices) = response["choices"].as_array() {
            for choice in choices {
                for field in ["content", "reasoning_content"] {
                    completion +=
                        self.count(choice["message"][field].as_str().unwrap_or(""), model);
                }
                if let Some(calls) = choice["message"]["tool_calls"].as_array() {
                    for call in calls {
                        completion +=
                            self.count(call["function"]["name"].as_str().unwrap_or(""), model);
                        completion +=
                            self.count(call["function"]["arguments"].as_str().unwrap_or(""), model);
                    }
                }
            }
        }
        if !response["usage"].is_object() {
            response["usage"] = json!({});
        }
        let usage = &mut response["usage"];
        if usage["prompt_tokens"].as_u64().is_none() {
            usage["prompt_tokens"] = json!(prompt);
        }
        if usage["completion_tokens"].as_u64().is_none() {
            usage["completion_tokens"] = json!(completion);
        }
        if usage["total_tokens"].as_u64().is_none() {
            usage["total_tokens"] = json!(
                usage["prompt_tokens"].as_u64().unwrap_or(0)
                    + usage["completion_tokens"].as_u64().unwrap_or(0)
            );
        }
    }
}
