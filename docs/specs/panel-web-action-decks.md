# ADeck (`packages/panel-web`) 实体卡台前端升级 Spec

> **状态**：已通过 `/grill-with-docs` 对齐（Q1–Q10 全部拍板）  
> **目标代码库**：`packages/panel-web`（React 19 + TypeScript + Vite 8 + Tailwind CSS v4 + `lucide-react` + `i18next`）  
> **配套工票**：`.scratch/panel-web-action-decks/issues/01-*.md` ~ `06-*.md`  
> **视觉与协议基准**：以现有仓库 `src/styles/tokens.css` 与本文档为准（`adeck_mission_control.html` 未入库）；**零新增依赖**，**不修改** `src/api/client.ts`、`src/api/hub_rest.ts`、`src/api/sse_store.ts` 协议契约。

---

## 1. 核心原则与架构红线

1. **保留全部既有业务能力**：`AttentionInbox`（升级为四卡台 `Action Decks`）、四阶段 `BriefWorkspace`、`FleetMonitor`（会话注入/中止）与 `AuthAndTokens`（Worker 节点与 Token 签发/吊销）。严禁添加假 KPI、装饰图表或模拟数据面板。
2. **反「AI 看板感」极简文案红线**：
   - 卡叠标题仅保留 `[图标] 标题 [数量徽章]` 一行，禁止副标题堆叠。
   - 卡片正面严格控制在 4 个视觉元素：顶部一行（项目名胶囊 + 相对时间）、加粗标题（`15px–16px`）、自然可读摘要（`13px`，最多 2 行）、该类型专属操作区与底部动作按钮。技术明细（`VerifyReport` 尾日志、脱敏 Diff、完整 `Stage2SpecSnapshot` 等）收进右侧上下文抽屉或 `BriefWorkspace`。
   - 禁止在页面底部添加口号栏或常驻快捷键提示条。
   - 顶栏**不设**「撤销」按钮（服务端无撤销已决 `AttentionCard` 的 API，避免制造假撤销心智）。
3. **安全与协议红线**：
   - 严守 **零源码红线**（仅展示脱敏路径、Diff Stat 与公开契约签名）。
   - `card.tier` 线协议值为蛇形小写 `"tier_1"` / `"tier_2"`（严禁写成 `"Tier1"` / `"Tier2"`）。
   - 阻塞式二次确认（**所有 `tier_2` 批准放行**、中止会话、吊销 Token、删除卡片/Brief）继续使用原生 `<dialog>` + `.showModal()`。

---

## 2. 四卡台（Action Decks）分桶与交互契约

新增纯函数模块 `packages/panel-web/src/lib/deck_buckets.ts`，输入 `selectOpenCards(state)`（保持 Hub 降序 `priority_score` 顺序），按以下**顺序优先级**确定性分桶：

| 卡叠 ID | 中文标题 | 强调色 Token | 匹配条件（按优先级） | 拖拽 / 主操作规则 |
| :--- | :--- | :--- | :--- | :--- |
| `grant` | **强授权** | `--c-grant` (`#fbbf24`) | `card.tier === "tier_2"`（含高危工具放行、冷恢复、自修升级等） | **两步授权**：右滑 `>105px`（移动端 `>90px`）、长按 `0.6s`、点击或 `Enter` 仅触发 Step 1（卡片原地回弹驻留并打开原生 `<dialog>` 二次确认）；在 `<dialog>` 确认后才播放径向冲击波并飞出离叠。左滑 / `E` 直接「压入叠底」（无弹窗）。 |
| `spec` | **定界与规格** | `--c-spec` (`#38bdf8`) | `card.kind === "stage2_grill"`、`card.kind === "stage2_spec_gate"` 或 `card.options` 含 `CARD_OPTION_REPLY_GRILL` / `CARD_OPTION_APPROVE_AND_FREEZE` | 严格对齐 `ADR-0020`（**不含**已挂起的 `Adopted`/`Rejected` 双方案胶囊）。`stage2_grill`：**禁用左右滑**，展示待答问题数与摘要，点击卡片直接路由跳转 `BriefWorkspace` Stage 2（`GrillReviewPanel`）。`stage2_spec_gate`：展示 Spec 摘要 + **批准冻结**主按钮。 |
| `reply` | **远程唤醒** | `--c-reply` (`#a78bfa`) | `card.options` 含 `CARD_OPTION_REPLY_UNMANAGED_PI` 或 `card.kind === "unmanaged_interactive_idle"` | 内置快捷回复胶囊 + **内联输入框**。**仅卡片头部非表单区域响应拖拽**；左滑「压入叠底」可用；右滑仅在输入框非空时触发发送，空文本不误唤醒。 |
| `batch` | **批阅与合入** | `--c-batch` (`#34d399`) | 其余 `tier_1` 卡片（含 `CARD_OPTION_ACCEPT_AND_MERGE` / `CARD_OPTION_ACCEPT_AND_TAG`） | 严格遵守 `GLOSSARY.md` 的 `QuickBatch` 定义：**仅对共享同一 `batch_group_id` 的同质 `tier_1` 子组**显示「一键批阅该组（N）」按钮。`stage4_sign_off`（合入/打标）留在 `batch` 叠但**永不参与批量**，仅支持逐张批准。 |

### 2.1 实体卡叠通用交互

- **默认叠放态**：每叠完整渲染顶牌 `cards[0]`；`cards.length >= 2` 渲染 1 层底边（`translateY(12px) scale(0.958)`），`>= 3` 渲染 2 层（`translateY(23px) scale(0.916)`）；悬停整叠时底层柔和上浮。
- **展开 / 收起整叠**：卡叠头部提供「展开 N」按钮，点击后以 `45ms` 错峰动画垂直扇形展开该叠全部卡片。
- **压入叠底（Skip to Back）**：点击叠底图标、左滑或按 `E` 键，纯前端本地队列偏移，将顶牌移至本叠末尾；**不发 API 请求，无需二次确认**（对 `tier_2` 同样免确认）。
- **单卡专注清台（Zen Focus）**：支持切换聚焦单个卡叠全宽处理，不改变 Hub 排序或后端状态。
- **按需上下文抽屉（Slide-Over Drawer）**：点击抽屉图标或按 `Space`，从右侧滑出详情面板展示完整 `VerifyReport` 尾日志或脱敏变更列表；`< 768px` 自动转为底部/全宽 Bottom Sheet。点击 `↗` 路由跳转至 `BriefWorkspace` 对应 Stage。
- **删除操作**：删除卡片或取消 Brief 必须经过原生 `<dialog>` 二次确认。

---

## 3. 壳层与导航收束方案

将原有左侧常驻 `Sidebar.tsx` 从默认 `AttentionInbox` 壳层中移除，最大化横向桌面空间给四卡叠：

- **桌面端顶栏（`>= 768px`）**：
  - 左侧：`ADeck` 品牌标 + 项目筛选胶囊（`全部项目` / 具体项目）+ `+ 新建 Brief` 按钮。
  - 居中：液态滑动分段胶囊（`#seg-indicator`）—— **`决策卡台`** · **`需求工作台`** · **`舰队与节点`**。
  - 右侧：`⌘K` 按钮 + **主题切换** + **紧凑菜单**（内含 `LocaleToggle` 中英文切换、节点与凭证快捷入口、退出登录）+ Worker/SSE 在线状态胶囊（Worker 离线告警继续以轻量状态/Banner 呈现）。
- **`舰队与节点` 视图**：内部使用二级 Tab 切换 **舰队监控（`FleetMonitor`）** 与 **节点与凭证（`AuthAndTokens`）**。
- **`需求工作台` 视图（`BriefWorkspace`）**：顶部提供 **项目 / Brief 切换下拉菜单**（含 **显示已归档** 开关），覆盖原 `Sidebar` 的多层级 `Project → Brief` 树能力。
- **哈希深链**：完整保留现有 `parseHash` / `serializeRoute` 与 `401` 登录态拦截逻辑。

---

## 4. 视觉与主题系统（增量扩展，非替换）

保留 `packages/panel-web/src/styles/tokens.css` 现有的 `light-dark()` + `<meta name="color-scheme">` 机制与 `dark` / `light` / `system` 三项基础极性，**新增**三套质感主题（通过 `<html data-theme="obsidian | porcelain | carbon">` 控制）：

- **`obsidian`**（深空丝绸，暗极性）：`--bg: #05070d`、`--surface: rgba(14, 18, 29, 0.82)`、`--surface-well: rgba(8, 11, 19, 0.65)`、`--border: rgba(255, 255, 255, 0.085)`、`--text-1: #f5f7fb` / `--text-2: #9aa5bc`。
- **`porcelain`**（瓷白玻璃，亮极性）：`--bg: #eef2f8`、`--surface: rgba(255, 255, 255, 0.86)`、`--surface-well: rgba(232, 238, 247, 0.72)`、`--border: rgba(15, 23, 42, 0.08)`、`--text-1: #0b1220` / `--text-2: #475569`。
- **`carbon`**（暖碳钛金，暗极性）：`--bg: #090807`、`--surface: rgba(22, 19, 16, 0.84)`、`--surface-well: rgba(13, 11, 9, 0.72)`、`--border: rgba(253, 224, 71, 0.09)`、`--text-1: #faf6ee` / `--text-2: #c5b8a3`。

`theme.ts` 向后兼容现有 `panel-color-scheme` 键值，新增独立质感主题键（例如 `panel-theme-preset`），默认不破坏现有用户偏好与单测。

### 4.1 材质与六组 GPU 微动效

全部动效仅操作 `transform` 与 `opacity`，并包裹 `@media (prefers-reduced-motion: reduce)` 降级：
1. **直接拖拽甩牌与弹性回弹**（`dx > 8px` 进入拖拽态；左拖 `< -105px` 移动端 `< -90px` 压入叠底；右拖对 `tier_1` 触发动作，对 `tier_2` 触发 Step 1 弹窗且卡片先回弹驻留）。
2. **3D 微距磁吸倾斜 + 鼠标跟随高光**（仅在 `(hover: hover) and (pointer: fine)` 成立时启用）。
3. **CSS `@property --beam-angle` 旋转流光棱镜边框**（聚焦卡叠顶牌 `::before`，`3.6s`）。
4. **长按充能微压 + 径向冲击波**（`tier_2` 满格 `0.6s` 后打开确认 `<dialog>`，在 `<dialog>` 确认后释放 `.shockwave-ring` 并离叠）。
5. **叠牌弹簧补位（`deckRise`）、空降入叠（`cardDropIn`）、错峰扇形展开（`fanCardIn` `45ms`）**。
6. **液态滑动分段导航胶囊（`#seg-indicator`）**。

---

## 5. 移动端单手审批适配（`< 768px`）

- 顶栏隐藏居中三段胶囊与 `⌘K`，仅保留品牌标（含在线状态点）、`+` 新建 Brief、主题/紧凑菜单按钮；无「撤销」按钮。
- 视口底部固定悬浮导航栏（`决策卡台` · `需求工作台` · `舰队与节点`），带 `padding-bottom: max(12px, env(safe-area-inset-bottom))`，主内容区预留 `pb-24`。
- 四卡叠收敛为顶部横向可滚动分类胶囊（`强授权 N` · `定界 N` · `唤醒 N` · `批阅 N`）+ 下方单叠全宽主卡台；触控热区 `>= 44px × 44px`；`touch-action: pan-y` 防止阻塞竖向滚动。
- Stage 3 Ticket DAG 在 `< 768px` 自动切换为按拓扑阶段分组的竖向工票卡片流（点击单票打开 Bottom Sheet / 详情抽屉）。
- `<dialog>` 保持 `max-w-[94vw]` 与安全内边距。

---

## 6. 键盘流与 `Cmd+K`

更新 `src/lib/keyboard.ts` 与 `src/components/command/CommandPalette.tsx`：
- `1–4`：聚焦对应卡叠（`grant` / `spec` / `reply` / `batch`）。
- `E`：将聚焦卡叠顶牌压入叠底（纯本地旋转，无弹窗）。
- `Space`：打开/关闭聚焦顶牌的上下文抽屉。
- `Enter`：触发主操作（`tier_2` 打开 `<dialog>` 二次确认；`stage2_grill` 跳转 `BriefWorkspace` Stage 2）。
- 输入框、`textarea`、`select`、`contenteditable` 或任意 `dialog[open]` 内自动抑制裸键快捷键。

---

## 7. 验收命令与检查要点

```bash
pnpm --filter panel-web typecheck
pnpm --filter panel-web test:unit
pnpm --filter panel-web build
pnpm --filter panel-web test:e2e
```

- `1440px`（4 列）、`1024px`（2 列）、`390px`（分类胶囊 + 单手主卡台 + 底部导航）零横向溢出与零顶栏挤压。
- `stage2_grill` 卡片不可左右滑，点击直达 `BriefWorkspace` Stage 2。
- `tier_2` 卡片右滑/长按仅打开原生 `<dialog>` 确认框，确认前不发请求、不离叠；左滑压入叠底免确认。
- `QuickBatch` 仅对同 `batch_group_id` 的同质 `tier_1` 子组开放，`stage4_sign_off` 不参与批量。
- 顶栏无假「撤销」按钮；主题切换同时保留既有 `dark`/`light`/`system` 与新增 `obsidian`/`porcelain`/`carbon`。
