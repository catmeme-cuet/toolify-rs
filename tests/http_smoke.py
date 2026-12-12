#!/usr/bin/env python3
"""真实 HTTP 冒烟测试. 在仓库根目录运行 python3 tests/http_smoke.py.

TOOLIFY_BIN 指定二进制路径, 默认 target/release/toolify-rs, 不解析 shell 命令.
仅依赖 Python 标准库, 配置和进程日志均写入自动清理的临时目录.
"""

import copy
import html
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.error import HTTPError, URLError
from urllib.request import ProxyHandler, Request, build_opener


ROOT = Path(__file__).resolve().parents[1]
TIMEOUT = 8
CLIENT_KEY = "smoke-client-key"
OPENER = build_opener(ProxyHandler({}))
TOOLS = [{"type": "function", "function": {
    "name": "reply", "description": "回复文本",
    "parameters": {"type": "object", "properties": {"body": {"type": "string"}},
                   "required": ["body"], "additionalProperties": False},
}}]


def encoded(value):
    return json.dumps(value, ensure_ascii=False).encode("utf-8")


def tool_xml(trigger, arguments, name="reply", cdata=True):
    payload = arguments if isinstance(arguments, str) else encoded(arguments).decode()
    payload = ("<![CDATA[" + payload.replace("]]>", "]]]]><![CDATA[>") + "]]>"
               if cdata else html.escape(payload, quote=True))
    return (trigger + "\n<function_calls><function_call><tool>" + name
            + "</tool><args_json>" + payload
            + "</args_json></function_call></function_calls>")


class Fixture(ThreadingHTTPServer):
    daemon_threads = True
    block_on_close = False

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Upstream)
        self.records = []
        self.errors = []
        self.lock = threading.Lock()
        self.handlers = []
        self.prefix_sent = threading.Event()
        self.release_tail = threading.Event()
        self.tail_sent = threading.Event()
        self.thread = threading.Thread(target=self.serve_forever, kwargs={"poll_interval": 0.05},
                                       daemon=True)
        self.thread.start()

    def process_request(self, request, client_address):
        thread = threading.Thread(target=self.process_request_thread,
                                  args=(request, client_address), daemon=True)
        with self.lock:
            self.handlers.append(thread)
        thread.start()

    def close(self):
        self.release_tail.set()
        self.shutdown()
        self.server_close()
        self.thread.join(TIMEOUT)
        deadline = time.monotonic() + TIMEOUT
        for thread in self.handlers:
            thread.join(max(0, deadline - time.monotonic()))
        if self.thread.is_alive() or any(t.is_alive() for t in self.handlers):
            raise AssertionError("fixture 线程未在超时内退出")


class Upstream(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        super().setup()
        self.connection.settimeout(TIMEOUT)
        self.connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

    def log_message(self, *args):
        pass

    def send_json(self, value, status=200):
        body = encoded(value)
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.wfile.flush()
        self.close_connection = True

    def event(self, content="", finish=None, fragmented=False):
        value = {"id": "chatcmpl-smoke", "object": "chat.completion.chunk",
                 "created": 1700000000, "model": self.body["model"], "choices": [{
                     "index": 0, "delta": {"content": content} if content else {},
                     "finish_reason": finish}]}
        data = b"data: " + encoded(value) + b"\n\n"
        # 每个字节独立写入, 包括 UTF-8 字符内部和 SSE 行边界.
        if fragmented:
            for byte in data:
                self.wfile.write(bytes([byte]))
                self.wfile.flush()
        else:
            self.wfile.write(data)
            self.wfile.flush()

    def do_POST(self):
        try:
            self.respond()
        except Exception as exc:
            with self.server.lock:
                self.server.errors.append(repr(exc))
            self.close_connection = True

    def respond(self):
        self.body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        scenario = self.body.get("metadata", {}).get("scenario", "text")
        with self.server.lock:
            attempt = sum(r["body"].get("metadata", {}).get("scenario") == scenario
                          for r in self.server.records)
            self.server.records.append({"path": self.path, "body": self.body,
                                        "authorization": self.headers.get("Authorization")})
        if scenario == "rate_limit":
            self.send_json({"error": {"message": "fixture rate limit"}}, 429)
            return
        prompt = "\n".join(m.get("content") or "" for m in self.body["messages"])
        match = re.search(r"<Function_[A-Za-z0-9]+_Start/>", prompt)
        trigger = match.group() if match else "<Function_fixture_Start/>"
        content = "普通文本: 你好 & hello"
        if scenario in {"tool", "live", "cdata", "entities", "buffered"}:
            arguments = {"body": "你好，世界"}
            if scenario == "cdata":
                arguments = {"body": "中文 a]]>b</args_json></function_calls> &"}
            elif scenario == "entities":
                arguments = {"body": "中文 <b>A & B</b> \"quoted\" 'single'"}
            content = tool_xml(trigger, arguments, cdata=scenario != "entities")
        elif scenario == "think":
            content = "<think>" + tool_xml(trigger, {"body": "不要调用"}) + "</think>可见答案"
        elif scenario == "multi":
            first = tool_xml(trigger, {"body": "第一"})
            second = tool_xml(trigger, {"body": "第二"})
            content = first.replace("</function_calls>", "") + second.split("<function_calls>", 1)[1]
        elif scenario in {"invalid", "retry"}:
            content = tool_xml(trigger, '{"body": broken}')
            if scenario == "retry" and attempt:
                content = tool_xml(trigger, {"body": "corrected"})
        elif scenario == "schema":
            content = tool_xml(trigger, {"body": 123})
        elif scenario == "off":
            content = tool_xml(trigger, {"body": "raw"})
        if not self.body.get("stream", False):
            self.send_json({"id": "chatcmpl-smoke", "object": "chat.completion",
                            "created": 1700000000, "model": self.body["model"],
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": content},
                                         "finish_reason": "stop"}]})
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        if scenario == "live":
            prefix = (trigger + '\n<function_calls><function_call><tool>reply</tool>'
                      '<args_json><![CDATA[{"body":"第一段参数')
            self.event(prefix)
            self.server.prefix_sent.set()
            if not self.server.release_tail.wait(TIMEOUT):
                raise AssertionError("未在上游尾部发送前读到参数 delta")
            self.server.tail_sent.set()
            self.event('，第二段"}]]></args_json></function_call></function_calls>')
        else:
            # XML 标签, CDATA 和实体都跨 SSE 事件切分, 字节切分再覆盖 UTF-8.
            for offset in range(0, len(content), 3):
                self.event(content[offset:offset + 3], fragmented=scenario in {"cdata", "entities"})
        self.event(finish="stop")
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


class App:
    def __init__(self, fixture, features=None):
        self.temp = tempfile.TemporaryDirectory(prefix="toolify-http-")
        self.process = None
        self.log = None
        try:
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                port = sock.getsockname()[1]
            self.url = "http://127.0.0.1:" + str(port)
            config = {
                "server": {"host": "127.0.0.1", "port": port, "timeout": 15,
                           "upstream_retry_attempts": 0, "upstream_retry_base_delay": 0.1,
                           "empty_response_retry": 0},
                "upstream_services": [
                    {"name": "openai", "base_url": "http://127.0.0.1:%d/a/v1/" % fixture.server_port,
                     "api_key": "fixture-a-key", "is_default": True,
                     "models": ["model-a", "alias:real-a", "pool:pool-a"]},
                    {"name": "other", "base_url": "http://127.0.0.1:%d/b/v1" % fixture.server_port,
                     "api_key": "fixture-b-key", "is_default": False,
                     "models": ["model-b", "pool:pool-b"]}],
                "client_authentication": {"allowed_keys": [CLIENT_KEY]},
                "features": {"enable_function_calling": True, "stream_tool_calls": True,
                             "enable_fc_error_retry": False, "fc_error_retry_max_attempts": 2,
                             "log_level": "ERROR", "key_passthrough": False,
                             "model_passthrough": False, "convert_developer_to_system": True},
            }
            config["features"].update(features or {})
            path = Path(self.temp.name) / "config.yaml"
            # JSON 是 YAML 子集, 保留原 config.yaml 的字段结构, 无需 PyYAML.
            path.write_text(json.dumps(config, ensure_ascii=False), encoding="utf-8")
            binary = Path(os.environ.get("TOOLIFY_BIN", "target/release/toolify-rs"))
            if not binary.is_absolute():
                binary = ROOT / binary
            self.log = open(Path(self.temp.name) / "process.log", "w+b")
            env = os.environ.copy()
            env.update({"NO_PROXY": "127.0.0.1,localhost", "no_proxy": "127.0.0.1,localhost"})
            self.process = subprocess.Popen([str(binary), "--config", str(path)], cwd=ROOT,
                                            env=env, stdin=subprocess.DEVNULL,
                                            stdout=self.log, stderr=subprocess.STDOUT)
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                if self.process.poll() is not None:
                    break
                try:
                    with OPENER.open(self.url + "/healthz", timeout=0.3) as response:
                        if response.status == 200:
                            return
                except (OSError, URLError):
                    pass
                time.sleep(0.05)
            self.log.seek(0)
            raise AssertionError("二进制启动失败或超时:\n" + self.log.read().decode("utf-8", "replace"))
        except BaseException:
            self.close()
            raise

    def close(self):
        try:
            if self.process is not None and self.process.poll() is None:
                self.process.terminate()
                try:
                    self.process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    self.process.kill()
                    self.process.wait(timeout=3)
        finally:
            if self.log is not None:
                self.log.close()
            self.temp.cleanup()

    def request(self, path="/v1/chat/completions", body=None, key=CLIENT_KEY):
        headers = {"Content-Type": "application/json"}
        if key is not None:
            headers["Authorization"] = "Bearer " + key
        request = Request(self.url + path, data=encoded(body) if body is not None else None,
                          headers=headers)
        try:
            return OPENER.open(request, timeout=TIMEOUT)
        except HTTPError as response:
            return response


def request_body(scenario="text", stream=False, **extra):
    body = {"model": "model-a", "messages": [{"role": "user", "content": "smoke"}],
            "tools": copy.deepcopy(TOOLS), "stream": stream,
            "metadata": {"scenario": scenario}}
    body.update(extra)
    return body


def sse_frames(response):
    """逐行读取真实 socket, 忽略 SSE 注释并要求 [DONE]."""
    data = []
    while True:
        line = response.readline()
        if not line:
            raise AssertionError("SSE 在 [DONE] 前结束")
        line = line.decode("utf-8").rstrip("\r\n")
        if line.startswith("data:"):
            data.append(line[5:].lstrip(" "))
        elif not line and data:
            payload = "\n".join(data)
            data.clear()
            if payload == "[DONE]":
                return
            value = json.loads(payload)
            if "error" in value:
                raise AssertionError("SSE 错误: " + repr(value))
            if value.get("object") == "chat.completion.chunk.internal":
                raise AssertionError("内部 SSE 元数据泄露")
            yield value


def stream_calls(frames):
    calls = {}
    for frame in frames:
        for choice in frame.get("choices", []):
            for delta in choice.get("delta", {}).get("tool_calls", []):
                call = calls.setdefault(delta["index"], {"id": "", "type": "", "function": {
                    "name": "", "arguments": ""}})
                for field in ("id", "type"):
                    if delta.get(field):
                        call[field] = delta[field]
                for field in ("name", "arguments"):
                    call["function"][field] += delta.get("function", {}).get(field, "")
    return [calls[index] for index in sorted(calls)]


class HttpSmoke(unittest.TestCase):
    def setUp(self):
        self.fixture = Fixture()
        self.addCleanup(self.assert_fixture_clean)
        self.addCleanup(self.fixture.close)
        self.app = None

    def assert_fixture_clean(self):
        self.assertEqual(self.fixture.errors, [], "fixture 上游异常")

    def start(self, **features):
        self.app = App(self.fixture, features)
        self.addCleanup(self.app.close)
        return self.app

    def json_request(self, body=None, status=200, **kwargs):
        with self.app.request(body=body, **kwargs) as response:
            raw = response.read()
            self.assertEqual(response.status, status, raw.decode("utf-8", "replace"))
            return json.loads(raw)

    def frames(self, body):
        with self.app.request(body=body) as response:
            self.assertEqual(response.status, 200)
            self.assertIn("text/event-stream", response.headers.get("Content-Type", ""))
            return list(sse_frames(response))

    def assert_calls(self, calls, expected):
        self.assertEqual(len(calls), len(expected))
        self.assertEqual(len({c["id"] for c in calls}), len(calls))
        for call, arguments in zip(calls, expected):
            self.assertTrue(call["id"])
            self.assertEqual(call["type"], "function")
            self.assertEqual(call["function"]["name"], "reply")
            self.assertEqual(json.loads(call["function"]["arguments"]), arguments)

    def test_health_auth_models(self):
        self.start()
        for path in ("/", "/healthz"):
            result = self.json_request(path=path, key=None)
            self.assertIn("status", result)
            self.assertEqual(result["config"]["upstream_services_count"], 2)
        for key in (None, "wrong-key"):
            for path, body in (("/v1/models", None), ("/v1/chat/completions", request_body())):
                self.assertIn("error", self.json_request(body, path=path, key=key, status=401))
        models = self.json_request(path="/v1/models")
        self.assertEqual(models["object"], "list")
        ids = [item["id"] for item in models["data"]]
        self.assertCountEqual(ids, ["model-a", "model-b", "alias", "pool"])
        self.assertEqual(self.fixture.records, [])

    def test_alias_default_and_multiple_upstreams(self):
        self.start()
        routes = [("model-a", "a", "model-a"), ("model-b", "b", "model-b"),
                  ("alias", "a", "real-a"), ("alias:real-a", "a", "real-a"),
                  ("unknown", "a", "unknown"), ("pool", None, None)]
        for model, service, actual in routes:
            with self.subTest(model=model):
                self.json_request(request_body(model=model))
                record = self.fixture.records[-1]
                if model == "pool":
                    actual = record["body"]["model"]
                    self.assertIn(actual, ("pool-a", "pool-b"))
                    service = actual[-1]
                self.assertEqual(record["path"], "/%s/v1/chat/completions" % service)
                self.assertEqual(record["body"]["model"], actual)
                self.assertEqual(record["authorization"], "Bearer fixture-%s-key" % service)

    def test_nonstream_tool_text_think_and_multiple_tools(self):
        self.start()
        for scenario in ("tool", "text", "think", "multi"):
            with self.subTest(scenario=scenario):
                result = self.json_request(request_body(scenario))
                choice = result["choices"][0]
                message = choice["message"]
                if scenario in ("tool", "multi"):
                    expected = ([{"body": "你好，世界"}] if scenario == "tool" else
                                [{"body": "第一"}, {"body": "第二"}])
                    self.assert_calls(message["tool_calls"], expected)
                    self.assertEqual(choice["finish_reason"], "tool_calls")
                    self.assertFalse(message.get("content"))
                else:
                    self.assertFalse(message.get("tool_calls"))
                    self.assertEqual(choice["finish_reason"], "stop")
                    self.assertIn("可见答案" if scenario == "think" else "你好", message["content"])
                forwarded = self.fixture.records[-1]["body"]
                self.assertNotIn("tools", forwarded)
                self.assertNotIn("tool_choice", forwarded)

    def test_live_arguments_arrive_before_upstream_tail(self):
        self.start()
        frames = []
        released = False
        try:
            with self.app.request(body=request_body("live", True)) as response:
                self.assertEqual(response.status, 200)
                for frame in sse_frames(response):
                    frames.append(frame)
                    deltas = [d for c in frame.get("choices", [])
                              for d in c.get("delta", {}).get("tool_calls", [])]
                    if not released and any(d.get("function", {}).get("arguments") for d in deltas):
                        self.assertTrue(self.fixture.prefix_sent.wait(1))
                        self.assertFalse(self.fixture.tail_sent.is_set())
                        self.fixture.release_tail.set()
                        released = True
        finally:
            self.fixture.release_tail.set()
        self.assertTrue(released, "没有在上游尾部前观察到非空 arguments")
        self.assert_calls(stream_calls(frames), [{"body": "第一段参数，第二段"}])
        argument_frames = [d for f in frames for c in f.get("choices", [])
                           for d in c.get("delta", {}).get("tool_calls", [])
                           if d.get("function", {}).get("arguments")]
        self.assertGreaterEqual(len(argument_frames), 2)
        self.assertIn("tool_calls", [c.get("finish_reason") for f in frames for c in f.get("choices", [])])

    def test_stream_cdata_entities_utf8_text_think_and_multi(self):
        self.start()
        for scenario in ("cdata", "entities", "text", "think", "multi"):
            with self.subTest(scenario=scenario):
                frames = self.frames(request_body(scenario, True))
                calls = stream_calls(frames)
                if scenario == "cdata":
                    self.assert_calls(calls, [{"body": "中文 a]]>b</args_json></function_calls> &"}])
                elif scenario == "entities":
                    self.assert_calls(calls, [{"body": "中文 <b>A & B</b> \"quoted\" 'single'"}])
                elif scenario == "multi":
                    self.assert_calls(calls, [{"body": "第一"}, {"body": "第二"}])
                else:
                    self.assertFalse(calls)
                    content = "".join(c.get("delta", {}).get("content") or ""
                                      for f in frames for c in f.get("choices", []))
                    self.assertIn("可见答案" if scenario == "think" else "你好", content)

    def test_tool_history_conversion(self):
        self.start()
        messages = [{"role": "developer", "content": "开发者指令"},
                    {"role": "assistant", "content": "before", "tool_calls": [{
                        "id": "call-history", "type": "function", "function": {
                            "name": "reply", "arguments": '{"body":"历史参数"}'}}]},
                    {"role": "tool", "tool_call_id": "call-history", "content": "历史结果"},
                    {"role": "user", "content": "继续"}]
        self.json_request(request_body(messages=messages))
        forwarded = self.fixture.records[-1]["body"]["messages"]
        self.assertFalse(any(m["role"] in ("tool", "developer") for m in forwarded))
        assistant = next(m for m in forwarded if m["role"] == "assistant")
        self.assertNotIn("tool_calls", assistant)
        for token in ("before", "<function_calls>", "<tool>reply</tool>", "历史参数"):
            self.assertIn(token, assistant["content"])
        result = next(m for m in forwarded if "历史结果" in (m.get("content") or ""))
        self.assertEqual(result["role"], "user")
        for token in ("reply", "历史参数", "<tool_result>", "</tool_result>"):
            self.assertIn(token, result["content"])

    def test_invalid_arguments_and_schema_return_502(self):
        self.start()
        for scenario in ("invalid", "schema"):
            with self.subTest(scenario=scenario):
                result = self.json_request(request_body(scenario), status=502)
                self.assertTrue(result["error"]["message"])
        self.assertEqual(len(self.fixture.records), 2)

    def test_upstream_429_preserved(self):
        self.start()
        for streaming in (False, True):
            with self.subTest(stream=streaming):
                result = self.json_request(request_body("rate_limit", streaming), status=429)
                self.assertIn("error", result)
        self.assertEqual(len(self.fixture.records), 2)

    def test_format_retry_nonstream_and_buffered_stream(self):
        self.start(enable_fc_error_retry=True,
                   fc_error_retry_prompt_template="REPAIR {error_details}\nRAW {original_response}")
        for streaming in (False, True):
            with self.subTest(stream=streaming):
                with self.fixture.lock:
                    self.fixture.records.clear()
                body = request_body("retry", streaming)
                if streaming:
                    frames = self.frames(body)
                    calls = stream_calls(frames)
                    argument_deltas = [d for f in frames for c in f.get("choices", [])
                                       for d in c.get("delta", {}).get("tool_calls", [])
                                       if d.get("function", {}).get("arguments")]
                    self.assertEqual(len(argument_deltas), 1)
                else:
                    calls = self.json_request(body)["choices"][0]["message"]["tool_calls"]
                self.assert_calls(calls, [{"body": "corrected"}])
                self.assertEqual(len(self.fixture.records), 2)
                retry = self.fixture.records[-1]["body"]
                self.assertFalse(retry.get("stream", False))
                self.assertEqual(retry["messages"][-2]["role"], "assistant")
                self.assertIn("broken", retry["messages"][-2]["content"])
                self.assertEqual(retry["messages"][-1]["role"], "user")
                self.assertIn("REPAIR", retry["messages"][-1]["content"])
                self.assertNotIn("{error_details}", retry["messages"][-1]["content"])
                self.assertNotIn("{original_response}", retry["messages"][-1]["content"])
        before = len(self.fixture.records)
        result = self.json_request(request_body("think"))
        self.assertFalse(result["choices"][0]["message"].get("tool_calls"))
        self.assertEqual(len(self.fixture.records), before + 1)

    def test_explicit_buffered_stream(self):
        self.start(stream_tool_calls=False)
        frames = self.frames(request_body("buffered", True))
        self.assert_calls(stream_calls(frames), [{"body": "你好，世界"}])
        argument_deltas = [d for f in frames for c in f.get("choices", [])
                           for d in c.get("delta", {}).get("tool_calls", [])
                           if d.get("function", {}).get("arguments")]
        self.assertEqual(len(argument_deltas), 1)
        for scenario in ("invalid", "schema"):
            with self.subTest(scenario=scenario):
                self.assertIn("error", self.json_request(request_body(scenario, True), status=502))

    def test_feature_off_key_and_model_passthrough(self):
        self.start(enable_function_calling=False, key_passthrough=True, model_passthrough=True)
        body = request_body("off", model="model-b", tool_choice="required")
        result = self.json_request(body)
        self.assertFalse(result["choices"][0]["message"].get("tool_calls"))
        self.assertIn("<function_calls>", result["choices"][0]["message"]["content"])
        record = self.fixture.records[-1]
        self.assertEqual(record["path"], "/a/v1/chat/completions")
        self.assertEqual(record["body"]["model"], "model-b")
        self.assertEqual(record["authorization"], "Bearer " + CLIENT_KEY)
        self.assertNotIn("tools", record["body"])
        self.assertNotIn("tool_choice", record["body"])
        self.assertEqual(record["body"]["messages"], body["messages"])
        self.json_request(request_body(model="provider:unknown"))
        self.assertEqual(self.fixture.records[-1]["body"]["model"], "provider:unknown")

    def test_custom_prompt_template(self):
        self.start(prompt_template="CUSTOM-BEGIN\n{tools_list}\nSIGNAL {trigger_signal}\nCUSTOM-END")
        result = self.json_request(request_body("tool"))
        self.assert_calls(result["choices"][0]["message"]["tool_calls"], [{"body": "你好，世界"}])
        prompt = self.fixture.records[-1]["body"]["messages"][0]
        self.assertEqual(prompt["role"], "system")
        self.assertIn("CUSTOM-BEGIN", prompt["content"])
        self.assertIn("CUSTOM-END", prompt["content"])
        self.assertIn("reply", prompt["content"])
        self.assertRegex(prompt["content"], r"SIGNAL <Function_[A-Za-z0-9]+_Start/>")
        self.assertNotIn("{tools_list}", prompt["content"])
        self.assertNotIn("{trigger_signal}", prompt["content"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
