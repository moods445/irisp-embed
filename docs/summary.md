# embed 实现总结

> 本文是 `embed/` 子项目的交付总结，接口细节见仓库根 `docs/embed/`。

## 1. 定位

可被宿主程序以普通软件包形式导入的 AI agent：Python `import irisp_embed`、Node `import { Agent } from '@irisp/embed'`、C++ 链接头文件与动态库。宿主不起额外进程、不开端口、不写应用配置，创建实例时传模型参数即可。

与根目录 TypeScript TUI agent（`src/`）、学习站（`study/`）完全独立，不复用代码。

## 2. 架构

```
宿主 (Python / Node / C++)
  ├─ irisp_embed (ctypes) ──────┐
  ├─ @irisp/embed (napi-rs) ────┤→ irisp-embed-core（唯一循环实现）
  └─ irisp_embed.h (C ABI) → irisp-embed-ffi ┘
                                      ↓
                        OpenAI 兼容 /chat/completions (SSE)
                        MCP server (stdio / streamable HTTP)
                        内置文件与 shell 工具
```

- 跨语言契约只用 C ABI，不用 Rust ABI
- Python / Node 直接调 core，C 系列走 FFI；循环逻辑只有一份
- `run()` 同步阻塞、事件回调在调用线程（Python / C++）；Node 的 `run()` 是异步任务，事件与工具回调经 ThreadsafeFunction 回到 JS 线程
- 工具回调用同步函数；失败以工具结果回灌模型，不 panic 跨边界

## 3. 能力清单

| 能力 | 说明 |
| --- | --- |
| Agent 循环 | 多轮工具往返，`max_turns` 默认 8，达上限返回 `provider_error` |
| OpenAI 兼容 | 宿主传 `base_url` / `model` / `api_key` / 温度 / 上限 / 超时；`stream_options` 可关闭 |
| 流式事件 | `reasoning_delta`、`text_delta`、`tool_call_start`、`tool_result`、`turn_end`、`error`、`done` |
| 思考过程 | 兼容 `reasoning_content` / `reasoning` / `thinking`；只推事件、不回灌历史 |
| 宿主工具 | Python / JS / C++ 同步回调 + JSON Schema 参数校验 |
| 内置工具 | `read_file` `write_file` `list_dir` `glob` `grep` `shell` |
| 审批 | 写文件与 shell 必须审批；**无回调默认拒绝**；路径限制在工作区内 |
| MCP client | stdio 与 streamable HTTP（携带 `Mcp-Session-Id`），工具注册为 `mcp__<server>__<tool>`，名称/schema 与宿主工具同规则校验 |
| MCP 发现 | `.agents/mcp.json` 向上 4 层 + `$HOME`，可用 `mcp.discover=false` 关闭；`timeout_ms` / `timeoutMs` 均可 |
| 取消 / 超时 | `cancel()` 保留部分文本；整轮超时与 120s 无数据均报 `timeout` |
| 多实例 | 每实例一份内存会话，可并发；同实例并发 run 返回 `busy` |
| 错误模型 | `invalid_config` `invalid_tool_spec` `invalid_args` `busy` `cancelled` `timeout` `rate_limited` `auth_error` `provider_error` `mcp_error` `tool_error` `internal` |

不做：会话落盘与压缩、子 Agent、技能系统、多模态、进程外 sidecar、OS 级沙箱。

## 4. 关键取舍

1. **C ABI 做契约**：Rust ABI 不稳定，C ABI 三语言都能消费。
2. **不做 sidecar**：目标是「像普通库一样导入」，边车需要进程与端口管理。
3. **事件用回调而非轮询**：三语言实现成本最低，宿主直接更新 UI。
4. **reasoning 不回灌**：部分 provider 拒绝历史里的 reasoning 字段，回灌易触发 400。
5. **不自动重试**：provider 会把限流包进 SSE 的 `{"error":...}`（HTTP 仍 200），自动重试会掩盖问题，改由 `rate_limited` 交宿主决策。
6. **内置工具默认关审批即拒绝**：嵌入别人程序不该默认拥有写盘与执行权。
7. **Node 不用 `@napi-rs/cli`**：插件就是带 `napi_register_module_v1` 的 cdylib，改名 `.node` 即可，零构建期 JS 依赖。
8. **Python 用 ctypes 而非 PyO3**：wheel 与 CPython ABI 无关（`py3-none-<platform>`），一套包通吃各版本。

## 5. 目录

```
embed/
├── Cargo.toml / rust-toolchain.toml / .gitignore
├── crates/irisp-embed-core/    协议、SSE、provider、tools(+builtin)、mcp、agent 循环
├── crates/irisp-embed-ffi/     C ABI、句柄表、字符串所有权、cbindgen 配置
├── bindings/python/            ctypes 包装、pytest、wheel 配置、示例
├── bindings/node/              napi-rs 插件、JS 包装、类型、node --test、示例
├── bindings/cpp/               C 头、RAII 包装、CMake、示例、冒烟
├── scripts/                    mock OpenAI / mock MCP / 打包 / 真实冒烟
└── dist/                       打包产物（gitignore）
```

## 6. 构建与使用

```bash
cd embed
bash scripts/build-all.sh          # dist/python/*.whl、dist/node/*.tgz、dist/cpp/*
```

```bash
# Python
pip install dist/python/irisp_embed-0.1.0-py3-none-linux_x86_64.whl
# Node
npm install dist/node/irisp-embed-0.1.0.tgz
# C++
cmake -S bindings/cpp -B build/cpp -DIRISP_EMBED_LIB_PATH=$PWD/dist/cpp/lib/libirisp_embed.so
```

最小示例：

```python
from irisp_embed import Agent

agent = Agent(base_url="http://host:8080/v1", model="gpt-4o-mini", api_key="sk-...")
agent.register_tool("lookup", "查订单", {"type": "object", "properties": {"id": {"type": "string"}}},
                    lambda args: {"status": "shipped"})
agent.on_event = lambda e: print(e.type, e.data)
print(agent.run("查一下订单 A1").text)
```

## 7. 验证结果（Linux x86_64 实测）

| 项 | 结果 |
| --- | --- |
| `cargo test --workspace` | 72 passed（49 单元 + 9 循环 + 7 HTTP/MCP 集成 + 7 FFI） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 无告警 |
| `pytest bindings/python/tests` | 12 passed |
| `node --test __test__/agent.test.mjs` | 11 passed，进程正常退出 |
| C++ CMake 构建 + `irisp_cpp_smoke` | 全部检查通过（离线与 mock 在线，含取消、并发替换审批） |
| wheel 装进干净 venv | 导入 + 流式 + reasoning 成功 |
| tgz 装进独立目录 | 导入 + 流式 + 事件成功 |
| `dist/cpp` 独立编译链接 | 通过 |
| 真实模型（Magpie `qnaigc/qiniu/conatus-free`） | 成功，返回 reasoning 61 tokens |

测试用 `scripts/mock_openai_server.py`（按提示词标记切换流式/工具/取消/限流/慢响应）与 `scripts/mock_mcp_server.py`（stdio JSON-RPC），不依赖外网。

## 8. 未验证与后续

- Windows / macOS 产物：构建配置与 `.github/workflows/embed-ci.yml` 就绪，**未在本机验证**；arm64 由 CI（macos-14）覆盖。
- 待办：CI 实跑三平台；会话落盘与压缩；sidecar 模式列为 v2。
- 详细任务进度：`todos/todo_embed_v1.md`；接口/协议/构建细节：根 `docs/embed/{api,protocol,build}.md`。
