//! 配置加载和模型路由. 依赖 serde, serde_yaml, rand 0.9.
//!
//! `Config::load` 在 YAML 解析后展开字符串值中的 `${ENV_VAR}`.
//! 只展开一遍, 不替换映射键; 未设置或非 Unicode 环境变量会返回错误.
//! 模板中的普通 `{tools_list}` 等占位符不受影响.

use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub server: Server,
    pub upstream_services: Vec<Upstream>,
    pub client_authentication: ClientAuthentication,
    #[serde(default)]
    pub features: Features,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Server {
    pub port: u16,
    pub host: String,
    pub timeout: u64,
    pub upstream_retry_attempts: u32,
    pub upstream_retry_base_delay: f64,
    // 上游示例包含此字段, Python 配置模型尚未声明它.
    pub empty_response_retry: u32,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            port: 8000,
            host: "0.0.0.0".into(),
            timeout: 180,
            upstream_retry_attempts: 3,
            upstream_retry_base_delay: 0.5,
            empty_response_retry: 1,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Upstream {
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub is_default: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ClientAuthentication {
    pub allowed_keys: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Features {
    pub enable_function_calling: bool,
    pub log_level: String,
    pub convert_developer_to_system: bool,
    pub prompt_template: Option<String>,
    pub key_passthrough: bool,
    pub model_passthrough: bool,
    pub enable_fc_error_retry: bool,
    pub fc_error_retry_max_attempts: u32,
    pub fc_error_retry_prompt_template: Option<String>,
    pub stream_tool_calls: bool,
}

impl Default for Features {
    fn default() -> Self {
        Self {
            enable_function_calling: true,
            log_level: "INFO".into(),
            convert_developer_to_system: true,
            prompt_template: None,
            key_passthrough: false,
            model_passthrough: false,
            enable_fc_error_retry: false,
            fc_error_retry_max_attempts: 3,
            fc_error_retry_prompt_template: None,
            stream_tool_calls: true,
        }
    }
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let source = std::fs::read_to_string(path).map_err(|e| {
            format!(
                "Failed to read configuration file '{}': {e}",
                path.display()
            )
        })?;
        Self::from_yaml(&source)
    }

    fn from_yaml(source: &str) -> Result<Self, String> {
        let mut value: serde_yaml::Value = serde_yaml::from_str(source)
            .map_err(|e| format!("Configuration file format error: {e}"))?;
        if value.is_null() {
            return Err("Configuration file is empty".into());
        }
        expand_values(&mut value)?;
        let mut config: Self = serde_yaml::from_value(value)
            .map_err(|e| format!("Configuration validation failed: {e}"))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&mut self) -> Result<(), String> {
        if self.server.port == 0 || self.server.timeout == 0 {
            return Err("server.port and server.timeout must be positive".into());
        }
        if self.server.upstream_retry_attempts > 10 {
            return Err("server.upstream_retry_attempts must be between 0 and 10".into());
        }
        if !self.server.upstream_retry_base_delay.is_finite()
            || !(0.1..=10.0).contains(&self.server.upstream_retry_base_delay)
        {
            return Err("server.upstream_retry_base_delay must be between 0.1 and 10.0".into());
        }
        if !(1..=10).contains(&self.features.fc_error_retry_max_attempts) {
            return Err("fc_error_retry_max_attempts must be between 1 and 10".into());
        }
        self.features.log_level = self.features.log_level.to_uppercase();
        if !["DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL", "DISABLED"]
            .contains(&self.features.log_level.as_str())
        {
            return Err(
                "log_level must be DEBUG, INFO, WARNING, ERROR, CRITICAL, or DISABLED".into(),
            );
        }
        validate_template(
            self.features.prompt_template.as_deref(),
            "prompt_template",
            &["{tools_list}", "{trigger_signal}"],
        )?;
        validate_template(
            self.features.fc_error_retry_prompt_template.as_deref(),
            "fc_error_retry_prompt_template",
            &["{error_details}", "{original_response}"],
        )?;
        if self.upstream_services.is_empty() {
            return Err("upstream_services cannot be empty".into());
        }
        // 默认服务的数量限制与上游一致, 包括 model_passthrough 模式.
        match self
            .upstream_services
            .iter()
            .filter(|s| s.is_default)
            .count()
        {
            0 => {
                return Err(
                    "Must have at least one default upstream service (is_default: true)".into(),
                )
            }
            1 => {}
            _ => return Err("Only one upstream service can be marked as default".into()),
        }
        if self.features.model_passthrough
            && !self.upstream_services.iter().any(|s| s.name == "openai")
        {
            return Err("When model_passthrough is enabled, an upstream service named 'openai' must be configured".into());
        }
        let mut services = HashSet::new();
        let mut entries = HashSet::new();
        let mut aliases = HashSet::new();
        let mut regular = HashSet::new();
        for service in &mut self.upstream_services {
            if service.name.trim().is_empty() {
                return Err("Service name cannot be empty".into());
            }
            if !services.insert(service.name.clone()) {
                return Err(format!("Duplicate service name: {}", service.name));
            }
            if !service.base_url.starts_with("http://") && !service.base_url.starts_with("https://")
            {
                return Err(format!(
                    "Service '{}': base_url must start with http:// or https://",
                    service.name
                ));
            }
            service.base_url = service.base_url.trim_end_matches('/').to_owned();
            let authority = service
                .base_url
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or("");
            if authority.is_empty()
                || authority.starts_with('/')
                || authority.chars().any(char::is_whitespace)
            {
                return Err(format!(
                    "Service '{}': base_url must contain a host",
                    service.name
                ));
            }
            if service.api_key.trim().is_empty() {
                return Err(format!(
                    "Service '{}': api_key cannot be empty",
                    service.name
                ));
            }
            if !self.features.model_passthrough && service.models.is_empty() {
                return Err(format!(
                    "Service '{}' must have at least one model when model_passthrough is disabled",
                    service.name
                ));
            }
            for model in &service.models {
                if model.trim().is_empty() {
                    return Err("model name cannot be empty".into());
                }
                if !entries.insert(model.clone()) {
                    return Err(format!("Duplicate model entry found: {model}"));
                }
                if let Some((alias, real)) = model.split_once(':') {
                    if alias.trim().is_empty() || real.trim().is_empty() {
                        return Err(format!(
                            "Invalid alias format in '{model}'. Both parts must not be empty."
                        ));
                    }
                    aliases.insert(alias.to_owned());
                } else {
                    regular.insert(model.clone());
                }
            }
        }
        if let Some(conflict) = aliases.intersection(&regular).next() {
            return Err(format!("Alias name '{conflict}' conflicts with model name"));
        }
        if self.client_authentication.allowed_keys.is_empty()
            || self
                .client_authentication
                .allowed_keys
                .iter()
                .any(|k| k.trim().is_empty())
        {
            return Err("allowed_keys cannot be empty and must contain non-empty API keys".into());
        }
        Ok(())
    }

    /// 精确匹配, alias 均匀随机选择, 然后回退到默认服务.
    /// 未匹配的含冒号名称仍按上游行为去掉第一个冒号前的部分.
    pub fn route(&self, model: &str) -> Result<(&Upstream, String), String> {
        if self.features.model_passthrough {
            let service = self
                .upstream_services
                .iter()
                .find(|s| s.name == "openai")
                .ok_or("model_passthrough requires an upstream service named 'openai'")?;
            return checked_route(service, model);
        }
        for service in &self.upstream_services {
            if let Some(entry) = service.models.iter().find(|entry| entry.as_str() == model) {
                return checked_route(service, actual_model(entry));
            }
        }
        let candidates: Vec<_> = self
            .upstream_services
            .iter()
            .flat_map(|service| {
                service.models.iter().filter_map(move |entry| {
                    entry
                        .split_once(':')
                        .filter(|(alias, _)| *alias == model)
                        .map(|(_, real)| (service, real))
                })
            })
            .collect();
        if !candidates.is_empty() {
            let (service, real) = candidates[rand::rng().random_range(0..candidates.len())];
            return checked_route(service, real);
        }
        let service = self
            .upstream_services
            .iter()
            .find(|s| s.is_default)
            .ok_or("No default service configured")?;
        checked_route(service, actual_model(model))
    }

    /// 返回去重且排序的可见模型名, alias:real 只展示 alias.
    pub fn models(&self) -> Vec<String> {
        self.upstream_services
            .iter()
            .flat_map(|s| &s.models)
            .map(|m| {
                m.split_once(':')
                    .map_or(m.as_str(), |(alias, _)| alias)
                    .to_owned()
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

fn actual_model(entry: &str) -> &str {
    entry.split_once(':').map_or(entry, |(_, real)| real)
}

fn checked_route<'a>(service: &'a Upstream, model: &str) -> Result<(&'a Upstream, String), String> {
    if service.api_key.trim().is_empty() {
        return Err(format!("API key not found for service '{}'", service.name));
    }
    Ok((service, model.to_owned()))
}

fn validate_template(template: Option<&str>, name: &str, required: &[&str]) -> Result<(), String> {
    if let Some(template) = template.filter(|s| !s.is_empty()) {
        if required.iter().any(|token| !template.contains(token)) {
            return Err(format!(
                "{name} must contain {} placeholders",
                required.join(" and ")
            ));
        }
    }
    Ok(())
}

fn expand_values(value: &mut serde_yaml::Value) -> Result<(), String> {
    match value {
        serde_yaml::Value::String(text) => {
            *text = expand_env_with(text, |name| std::env::var(name).map_err(|_| ()))?;
        }
        serde_yaml::Value::Sequence(items) => {
            for item in items {
                expand_values(item)?;
            }
        }
        serde_yaml::Value::Mapping(map) => {
            for value in map.values_mut() {
                expand_values(value)?;
            }
        }
        serde_yaml::Value::Tagged(tagged) => expand_values(&mut tagged.value)?,
        _ => {}
    }
    Ok(())
}

fn expand_env_with(
    text: &str,
    mut lookup: impl FnMut(&str) -> Result<String, ()>,
) -> Result<String, String> {
    let mut result = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        result.push_str(&rest[..start]);
        let suffix = &rest[start + 2..];
        let Some(end) = suffix.find('}') else {
            result.push_str(&rest[start..]);
            return Ok(result);
        };
        let name = &suffix[..end];
        let valid = !name.is_empty()
            && name.bytes().enumerate().all(|(i, c)| {
                c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit())
            });
        if valid {
            result.push_str(&lookup(name).map_err(|_| {
                format!("Environment variable '{name}' is not set or is not valid Unicode")
            })?);
        } else {
            result.push_str(&rest[start..start + 2 + end + 1]);
        }
        rest = &suffix[end + 1..];
    }
    result.push_str(rest);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "upstream_services:\n  - name: openai\n    base_url: https://example.com/v1/\n    api_key: secret\n    is_default: true\n    models: [z, 'a:real-1', 'a:real-2']\nclient_authentication:\n  allowed_keys: [client]\n";

    #[test]
    fn defaults_and_visible_models_match_upstream() {
        let config = Config::from_yaml(BASE).unwrap();
        assert_eq!(config.server.port, 8000);
        assert_eq!(config.server.timeout, 180);
        assert_eq!(config.server.upstream_retry_attempts, 3);
        assert_eq!(config.server.upstream_retry_base_delay, 0.5);
        assert_eq!(config.server.empty_response_retry, 1);
        assert!(config.features.enable_function_calling);
        assert!(config.features.convert_developer_to_system);
        assert!(config.features.stream_tool_calls);
        assert!(!config.features.enable_fc_error_retry);
        assert!(!config.features.key_passthrough);
        assert!(!config.features.model_passthrough);
        assert_eq!(config.features.fc_error_retry_max_attempts, 3);
        assert_eq!(config.features.log_level, "INFO");
        assert_eq!(
            config.upstream_services[0].base_url,
            "https://example.com/v1"
        );
        assert_eq!(config.models(), vec!["a", "z"]);
    }

    #[test]
    fn exact_alias_and_default_routes() {
        let config = Config::from_yaml(BASE).unwrap();
        assert_eq!(config.route("a:real-2").unwrap().1, "real-2");
        for _ in 0..32 {
            let (service, model) = config.route("a").unwrap();
            assert_eq!(service.name, "openai");
            assert!(["real-1", "real-2"].contains(&model.as_str()));
        }
        assert_eq!(config.route("unknown").unwrap().1, "unknown");
        assert_eq!(config.route("unknown:real").unwrap().1, "real");
    }

    #[test]
    fn passthrough_accepts_empty_models_and_preserves_model() {
        let source = BASE.replace("[z, 'a:real-1', 'a:real-2']", "[]")
            + "features:\n  model_passthrough: true\n";
        let config = Config::from_yaml(&source).unwrap();
        assert_eq!(config.route("provider:model").unwrap().1, "provider:model");
        assert!(Config::from_yaml(&source.replace("name: openai", "name: other")).is_err());
    }

    #[test]
    fn rejects_missing_default_duplicates_and_alias_conflicts() {
        assert!(Config::from_yaml(&BASE.replace("is_default: true", "is_default: false")).is_err());
        assert!(Config::from_yaml(&BASE.replace("[z, 'a:real-1', 'a:real-2']", "[z, z]")).is_err());
        assert!(
            Config::from_yaml(&BASE.replace("[z, 'a:real-1', 'a:real-2']", "[a, 'a:real']"))
                .is_err()
        );
        assert!(Config::from_yaml(&BASE.replace("[z, 'a:real-1', 'a:real-2']", "['a:']")).is_err());
        let mut config = Config::from_yaml(BASE).unwrap();
        let mut duplicate = config.upstream_services[0].clone();
        duplicate.is_default = false;
        duplicate.models = vec!["other".into()];
        config.upstream_services.push(duplicate);
        assert!(config.validate().unwrap_err().contains("Duplicate service"));
    }

    #[test]
    fn validates_limits_and_templates() {
        for suffix in [
            "server:\n  port: 0\n",
            "server:\n  timeout: 0\n",
            "server:\n  upstream_retry_attempts: 11\n",
            "server:\n  upstream_retry_base_delay: 0.01\n",
            "features:\n  fc_error_retry_max_attempts: 0\n",
            "features:\n  prompt_template: '{tools_list}'\n",
            "features:\n  fc_error_retry_prompt_template: '{error_details}'\n",
        ] {
            assert!(
                Config::from_yaml(&(BASE.to_owned() + suffix)).is_err(),
                "{suffix}"
            );
        }
        assert!(
            Config::from_yaml(&BASE.replace("allowed_keys: [client]", "allowed_keys: []")).is_err()
        );
        assert!(Config::from_yaml(&BASE.replace("api_key: secret", "api_key: ' '")).is_err());
        let config =
            Config::from_yaml(&(BASE.to_owned() + "features:\n  log_level: debug\n")).unwrap();
        assert_eq!(config.features.log_level, "DEBUG");
    }

    #[test]
    fn environment_expansion_is_single_pass_and_does_not_touch_template_tokens() {
        let result = expand_env_with("${KEY}|{tools_list}|${KEY}", |name| {
            assert_eq!(name, "KEY");
            Ok("a: #\n${OTHER}".into())
        })
        .unwrap();
        assert_eq!(result, "a: #\n${OTHER}|{tools_list}|a: #\n${OTHER}");
        assert!(expand_env_with("${MISSING}", |_| Err(())).is_err());
        assert_eq!(
            expand_env_with("${not-valid}", |_| panic!()).unwrap(),
            "${not-valid}"
        );
    }
}
