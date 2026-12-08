# `pi-panel-bridge`（M6-L1）

控制平面在每个编码 Agent 会话中加载的 `pi` 扩展插件（详见 `docs/specs/m6-agent-plugins.md` 与 `GLOSSARY.md` §1 *L1 Agent Bridge Extension*）。

它在每个会话中只做两件事之一：

| 会话类型 | 扩展行为 |
| :--- | :--- |
| **托管会话**（由 `panel-worker` 的 `PiDriver` 启动，设置了 `PANEL_SESSION_ID`） | 注入 `PANEL_PROFILE` 允许的结构化工具，在当前 Turn 内校验 Stage 2 提交，并在 `pi.on("tool_call")` 中拦截越界写入与 Tier 2 高危命令。**不上报生命周期遥测**——`pi --mode rpc` 是唯一生命周期通道。 |
| **非托管会话**（开发者自己的终端，未设置 `PANEL_SESSION_ID`） | 不注册控制平面工具，也不挂接 `tool_call` 拦截钩子；仅向 `POST /ipc/v1/unmanaged/heartbeat` 上报会话状态，以便在 `FleetMonitor` 中展示。无需手动配置：未设置 `PANEL_IPC_URL`/`PANEL_IPC_TOKEN` 时会自动读取 `local_ipc` 发布在 `~/.panel/ipc.addr` 和 `~/.panel/ipc.token` 中的端点；若文件不存在，则静默降级为“无监控端”模式。 |

## 加载方式

`package.json` 声明了 `pi` 读取的扩展清单，因此可直接作为包被发现，无需扫描目录：

```json
{ "pi": { "extensions": ["./src/index.ts"] } }
```

`test/manifest.test.ts` 通过 `@earendil-works/pi-coding-agent@1.7.0` 的真实 `discoverAndLoadExtensions` 加载本包，从而确保清单、入口文件与工厂函数在真实宿主环境下均可正常工作。

## Profile 与工具映射

* `stage2_explore` —— `git_ro_query`、`submit_stage2_explore`
* `stage2_compare` —— `git_ro_query`、`submit_stage2_compare`
* `stage3_ticket` —— `ask_human_decision`，外加 `tool_call` 写入/命令门控

## Turn 内自修复

`submit_stage2_explore` / `submit_stage2_compare` 在 `execute()` 内部同步向 `local_ipc` 发起 `POST`。若返回 `422 Unprocessable Entity`，会转换为 `{ isError: true, content: [...] }`，逐行列出每个违规项的 `field_path`、`message` 和 `remediation_hint`（格式：`[source] field_path: message (Hint: …)`），使 Agent 能在同一 Turn 内直接修正产物并重新提交，避免因进程重启而丢失探索上下文。

## 心跳上报（仅非托管会话）

`UnmanagedHeartbeatProbe` 上报 `session_id`、`cwd`、`state`、`active_tool`、严格递增的 `seq_id` 与 `reported_at_ms`——每次上报都携带 `cwd`，因为 `FleetMonitor` 按心跳渲染工作目录。`stop()` 会清除周期定时器，然后**等待**最终 `"completed"` 状态 POST 完成（带短时上限），而不是发后即忘：因为 `pi` 在 `session_shutdown` 后会立即退出，若终态未能送达，会话将永远停留在 Fleet Monitor 的 `running` 状态。托管会话不发送任何此类心跳：`pi --mode rpc` 是其唯一通道。

## 安全边界

* `git_ro_query` —— 仅允许 `status`、`log`、`show`、`diff`、`ls-files`、`blame` 子命令，通过 `execFile("git", […])` 执行（无 shell）。每次调用都会附带 `--no-pager` 与 `--no-optional-locks`，所有涉及 diff 的子命令还会附带 `--no-ext-diff` 与 `--no-textconv`：否则仓库的 `.gitattributes`/`.git/config` 可能将外部 diff 或 textconv 过滤器绑定到路径上，导致“只读”查询意外执行外部程序。任何写入、派生进程、重配置或重定位 Git 的参数（`--exec`、`--upload-pack`、`--receive-pack`、`--output`、`--config-env`、`--git-dir`、`--work-tree`）以及读取调用者指定文件的参数（`--contents`、`--exclude-from`、`--ignore-revs-file`、`--no-index`、`--ext-diff`、`--textconv`、`-X`）均会被拒绝。子命令自身的选项仍可正常使用（例如 `git blame -C`、`git diff -C`、`git log -c`），因为参数始终放在子命令**之后**，不会被解析为 Git 全局 `-c`/`-C`。所有路径参数都会通过 `realpath` 解析（针对目标路径或其最深已存在父目录），防止工作树内的符号链接读取外部文件。
* `tool_call` —— `write`/`edit` 目标路径严格按照 `pi@1.7.0` 的方式解析（去除前导 `@`、展开 `~`、转换 `file://` URL，再基于会话 `cwd` 解析），随后经 `realpath` 解析并与 `PANEL_OWNED_PATHS` 匹配；匹配器与 Phase A 保持一致（`src/owned-paths.ts`，移植自 `panel-worker/src/owned_paths.rs`）。越界写入会被**立即硬拒绝**：`owned_paths` 边界绝不会挂起等待人工放行（见 `docs/adr/0013-…`）。
* 高危 Shell 命令（`bash`、`powershell` 等）会向 `POST /ipc/v1/tier2/gate-check` 发起询问，客户端超时设为 660 秒，以便 Worker 在等待 Commander 决策期间保持调用挂起；返回 `allow` 时当前调用原地继续执行，而 `block`、`deny`、超时或门控不可达时均予以阻断——钩子绝不 fail-open。命令会按照与 Worker `local_ipc::normalize_command` 完全一致的规范化形式发送（去除 Shell 引号、折叠 Git 全局选项、规范化 `rm` 参数），确保换种写法在两端仍被识别为同一命令。
* 每次请求均通过 `X-Panel-Ipc-Token` 请求头携带 IPC 令牌。

## 开发与测试

```bash
pnpm install                 # 在仓库根目录执行
pnpm --filter pi-panel-bridge typecheck
pnpm --filter pi-panel-bridge test
```

直接从源码加载到 `pi` 中（`pi` 使用 jiti，无需构建步骤）：

```bash
pi --extension ./packages/pi-panel-bridge/src/index.ts
```

测试会在真实的本地回环 HTTP 服务器（`test/support/ipc-server.ts`，即模块 Spec 所要求的接缝）以及真实的临时 Git 仓库上运行真实的 `execute()` 与钩子代码。传输层不做任何 Mock，被拒绝的 `git_ro_query` 参数也会断言绝不会派生子进程。
