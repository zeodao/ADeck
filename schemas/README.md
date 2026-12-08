# 生成的契约产物（`schemas/`）

本目录中的文件均**由 `crates/panel-protocol` 中的 Rust 类型自动生成**。请勿手动修改：Rust crate 是唯一的事实来源（Single Source of Truth），任何手动修改都会在下一次导出时被覆盖，并被漂移检查门控拦截。

* `schemas/json/<Type>.schema.json` —— 为每个导出的根类型生成的 JSON Schema **Draft 2020-12**（包含传输信封、状态对齐帧、`solution-mcp` 工具契约、本地回环 IPC、Stage 1–4 领域载荷以及状态枚举）。每个文件都自带完整的 `$defs`，可独立完成校验。
* `schemas/typescript/panel-protocol.d.ts` —— 对应的 TypeScript 类型声明，包含可供 `panel-web` 与 `pi-panel-bridge` 进行穷尽分支检查的判别联合类型（如 `{ type: "dispatch_explore"; data: ... }`）。

## 重新生成

```bash
cargo run -p panel-protocol --bin export_schemas -- --write
```

## 校验（CI 门控）

```bash
cargo run -p panel-protocol --bin export_schemas -- --check
```

当已提交的产物与 Rust 类型渲染结果逐字节一致时，`--check` 返回退出码 `0`；若存在缺失（`missing`）、变更（`modified`）或过期冗余（`stale`，即注册表已不再生成该文件），则以非零状态退出。生成输出具有确定性，因此任何 diff 都代表真实的契约变更——请将 Rust 代码修改与重新生成的产物放在同一提交中。

## 消费方

| 消费方 | 使用产物 |
| :--- | :--- |
| `panel-web` | `schemas/typescript/panel-protocol.d.ts`、`schemas/json/AttentionCard.schema.json`、`AcceptanceBundle`、`ComparisonReport`、状态枚举 |
| `pi-panel-bridge` | `schemas/typescript/panel-protocol.d.ts`（`LocalIpcRequest`/`LocalIpcResponse`、`ViolationEntry`）、`schemas/json/IpcValidationErrorResponse.schema.json` |
| `panel-hub` / `panel-worker` | 直接依赖 Rust crate；本目录下的 Schema 作为跨语言同一契约的校验依据 |
| `solution-mcp` | `schemas/json/SubmitSolutionArgs.schema.json`、`GetSolutionStatusArgs`、`GetSolutionStatusResult`、`RefineSolutionArgs` |
