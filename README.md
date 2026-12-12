# Toolify-rs

[![Rust CI and GHCR](https://github.com/catmeme-cuet/toolify-rs/actions/workflows/build.yml/badge.svg)](https://github.com/catmeme-cuet/toolify-rs/actions/workflows/build.yml)

用 Rust 重写的 [Toolify](https://github.com/funnycups/Toolify), 通过提示词和 XML 协议, 为 OpenAI 兼容模型接口补充函数调用能力. 参考上游提交 `d2dc09066f20351f090f85e4bd3d6772d55fccfd`, 保留 GPL-3.0-or-later 许可证和原作者署名.

支持 `/v1/chat/completions` 和 `/v1/models`, 包括非流式响应, SSE 增量工具参数, 多工具调用, `<think>` 标签处理, CDATA 和 XML 实体, 工具历史上下文, 模型别名随机路由, 默认上游, 客户端 Bearer 认证, 密钥与模型透传, 自定义提示词, JSON Schema 校验以及函数调用格式错误重试. HTTP 服务使用 Axum/Tokio, 上游请求使用 reqwest/rustls. 运行镜像不依赖 Python 或 Node.js.

## Docker 部署

镜像地址: `ghcr.io/catmeme-cuet/toolify-rs`, 提供 `linux/amd64` 和 `linux/arm64`. `latest` 跟随通过云端测试的 `main`, `sha-<完整提交 SHA>` 对应指定提交, `run-<run ID>-<attempt>` 对应单次构建. 使用镜像 digest 可以固定实际部署内容.

```bash
curl -fsSLO https://raw.githubusercontent.com/catmeme-cuet/toolify-rs/main/config.example.yaml
cp config.example.yaml config.yaml
# 编辑 config.yaml, 设置真实的上游和客户端 API key.
chmod 644 config.yaml
docker run -d --name toolify-rs --restart unless-stopped \
  -p 8000:8000 \
  -v "$PWD/config.yaml:/app/config.yaml:ro" \
  ghcr.io/catmeme-cuet/toolify-rs:latest
```

也可以下载仓库的 `compose.yaml`, 在同一目录准备 `config.yaml` 后执行 `docker compose up -d`. 服务默认监听 `0.0.0.0:8000`. 镜像以 UID/GID `65532` 运行, 挂载的配置文件必须允许该用户读取. 示例配置只包含占位值, 不包含可用凭证. 请勿把真实配置提交到 Git.

如果 GHCR Package 尚未开放匿名拉取, 可从 [GitHub Releases](https://github.com/catmeme-cuet/toolify-rs/releases) 公开下载 `toolify-rs-docker-linux-amd64.tar.gz` 或 `toolify-rs-docker-linux-arm64.tar.gz`, 校验同目录 SHA-256 后加载:

```bash
sha256sum -c SHA256SUMS-docker-amd64
docker load -i toolify-rs-docker-linux-amd64.tar.gz
# 将上方 docker run 示例的镜像名改为 toolify-rs:v0.1.0-amd64.
```

GHCR 镜像包的可见性独立于仓库, 账号持有人需在 [Package settings](https://github.com/users/catmeme-cuet/packages/container/toolify-rs/settings) 中设为 Public. Release 中的 Docker 归档由对应版本的 GHCR 镜像导出, 附带原始 digest, 无需 GitHub 账号即可下载. Linux 二进制由 Ubuntu 24.04 构建, 需要兼容的 glibc; Docker 镜像包含匹配的运行环境.

```bash
curl http://localhost:8000/healthz
curl http://localhost:8000/v1/models \
  -H 'Authorization: Bearer replace-with-client-api-key'
curl http://localhost:8000/v1/chat/completions \
  -H 'Authorization: Bearer replace-with-client-api-key' \
  -H 'Content-Type: application/json' \
  -d '{"model":"gpt-4o-mini","messages":[{"role":"user","content":"北京天气如何?"}],"tools":[{"type":"function","function":{"name":"get_weather","description":"查询城市天气","parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}}],"stream":false}'
```

OpenAI SDK 的 `base_url` 设置为 `http://你的服务器:8000/v1`, `api_key` 使用 `client_authentication.allowed_keys` 中的一个密钥. Toolify 返回工具名称和参数; 工具执行由客户端负责, 执行结果通过后续 `role: tool` 消息传回.

## 配置与迁移

配置结构沿用上游 YAML, 详见 [config.example.yaml](config.example.yaml). 字符串值支持 `${ENV_VAR}` 单遍环境变量展开, 未设置变量会在启动时报错; Docker 用户可通过 `--env` 传入变量. 迁移时将原 `config.yaml` 挂载到 `/app/config.yaml`, 并先执行配置校验:

```bash
docker run --rm -v "$PWD/config.yaml:/app/config.yaml:ro" \
  ghcr.io/catmeme-cuet/toolify-rs:latest --config /app/config.yaml --check-config
```

`upstream_services` 需要一个 `is_default: true` 服务. 模型条目 `alias:actual-model` 将别名映射到真实模型, 多个同名别名会随机选择目标, 未匹配模型使用默认服务. `features.model_passthrough: true` 时固定使用名为 `openai` 的服务. `features.key_passthrough: true` 时先验证客户端密钥, 再将该密钥发往上游.

`features.stream_tool_calls` 默认开启, 模型输出的参数会转换成 OpenAI `delta.tool_calls` 片段. 开启 `enable_fc_error_retry` 或关闭 `stream_tool_calls` 时, 服务先缓冲并校验完整响应, 再发送 SSE. 这会延迟首个响应片段. 在增量模式中, 无效工具调用通过 SSE `error` 事件数据报告; 已发送的参数不能撤回. 非流式和缓冲模式将解析错误返回为 HTTP 502. 连接错误与超时使用 `server.upstream_retry_attempts` 重试, 已开始的流不会重放.

上游有效 `usage` 字段优先保留, 包括有效的零值. 缺失项使用 tiktoken BPE 估算, 包含 `reasoning_content`; 未知模型默认 `o200k_base`. 图片 token, 厂商私有分词和重试产生的总计费量无法据此精确计算. SSE 中仅在 `stream_options.include_usage: true` 时返回 usage 分块. 开启函数格式重试时要求 `n=1`, 避免多 choice 的错误纠正覆盖其它候选结果. `server.empty_response_retry` 作为原示例兼容字段读取, 不触发额外空响应重试.

请求体上限为 4 MiB, 上游响应或单次 SSE 数据总量上限为 16 MiB. 健康检查 `/` 和 `/healthz` 无需认证, 不暴露凭证. API 端点需要 Bearer 认证. 日志不记录密钥或完整对话.

## 云端构建

所有 Rust 编译, 单元测试, Clippy, HTTP/SSE 回归测试和 Docker 发布均由 [GitHub Actions](https://github.com/catmeme-cuet/toolify-rs/actions) 执行, 发布流程见 [build.yml](.github/workflows/build.yml). 本次重写没有在本地执行 Rust 编译.

CI 在原生 amd64 和 arm64 Runner 上构建, 将通过测试的二进制直接装入多架构镜像, 避免 QEMU 下编译 Rust. `Cargo.lock` 和固定 Rust 工具链随代码提交. 普通分支和 PR 运行验证, `main` 和版本标签在验证成功后发布 GHCR 镜像. Actions Artifacts 包含 Linux 二进制压缩包和 SHA-256 清单.

`tests/http_smoke.py` 使用 Python 标准库启动真实 Rust 服务和可控的 HTTP/SSE 上游, 验证代理协议. 这些测试不依赖模型提供商凭证, 不代表已经验证各个真实模型的提示词遵循能力.

仓库也提供源码构建用 `Dockerfile`. 在自己的构建环境中可执行 `docker build -t toolify-rs .`; 发布流水线使用 `Dockerfile.release` 装载云端产物.

## 许可证

GPL-3.0-or-later, 见 [LICENSE](LICENSE) 和 [NOTICE](NOTICE). 原项目 Copyright (C) 2025 FunnyCups. 本仓库为经过修改的 Rust 重写版本, 与原 Python 项目分别维护.
