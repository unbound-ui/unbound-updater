# Windows 11 设置界面像素级设计规范（Win11 Settings Design）

本技能基于 Windows 11 24H2 设置壳层（Build `26100.33828`，`96 DPI / 100%` 缩放，明/暗双主题 UIA 树 + 逐像素边缘扫描）的全部 5 份实测调查报告沉淀而成，是 `unbound-ui` 设置系统（Phase 2 及后续所有设置页开发与验收）的**唯一像素级真相源**。

- **溯源调查**：分片 A 主页与系统核心（`#1044`）、分片 B 个性化与应用列表（`#1045`）、分片 C 设备/网络/时间语言/辅助功能（`#1046`）、分片 D 更新/隐私安全/账户（`#1047`）、交互微行为专项（`#1048`）；父规格 `#1042`、`#1408`。
- **职责边界**：本技能管设置页面的布局像素、交互亮度方向、组件选型、图标分层与页面范式；通用 WinUI 3 控件 Token、24 态 `Stable Shape` 与能力边界门禁见 `fluent-control-design`。

## 核心硬约束 Checklist（开发与验收必查）

在提交任何设置页或设置容器改动前，必须逐项核对以下硬约束：

- [ ] **设置侧栏 `12px` 对称边距与头部齐平**：全部设置侧栏入口统一消费单一真相源常量 `SETTINGS_SIDEBAR_PADDING_X = 12.0`（左右对称 **`12px`** 内边距，`36px` 项高 + `4px` 项间距，总节距 **`40px`**，L1 分类图标 **`20px`**）；顶部标题与搜索框额外水平内缩归零（`0px`），与导航选中胶囊左缘在 **`12px`** 处严格垂直齐平（严禁各视图硬编码魔数或退回窄边距）。
- [ ] **扁平一级侧栏、数量预算与零分组小标题红线（对齐 Windows 11 设置哲学）**：设置侧栏必须通过 `SettingsRegistry::project_sidebar` / `project_sidebar_for_state` 单源投影为**扁平顶级域列表**（三段语义锚定：`Experience` → `App` → `System`，固定 `Footer <= 2` 项），**禁止在设置侧栏渲染次级灰色分组小标题**来堆砌碎片化长列表；侧栏总项数控制在 **6–10 项舒适区间、硬上限 `<= 12` 项**，区段间仅用极细 `9px` 水平分隔线（`SETTINGS_SIDEBAR_SEPARATOR_HEIGHT = 9.0`，自动去孤儿分隔线）隔开；当应用功能增多、侧栏逼近上限或单页过密时，**严禁继续拆分侧栏条目或恢复侧栏分组头**，必须按下方「三级渐进折叠行为模型」在右侧内容区收拢为 `SettingsExpander` 或钻入卡（`>`）二级子页；内置模块权威命名锁定（含 `Language & Region` / `语言与区域`、`Network & Proxy` / `网络与代理`、`Updates` / `更新`），严禁下游绕过注册表手写侧栏或篡改内置图标/命名。
- [ ] **外框间距与视觉缝隙**：同节相邻卡片外框间距严格 **`3px`**（含上下各 `1px` 描边形成 **`5px`** 视觉填充缝隙，节距 `72px`/`73px`），严禁硬编码 `4px` 或把独立设置项塞进无间距单卡。
- [ ] **分节节奏与强类型防逃逸（ADR-0079 Phase 7）**：上节末卡到底下分节标题 **`32px`**（`SectionDensity::Settings`），分节标题统一 `14px` SemiBold（`font_size::BODY_STRONG` + `weight::SEMIBOLD`，行高 **`19px`**），标题到首张卡片 **`8px`**（跨节卡到卡总距 `59px`）；所有设置分节必须经由 `SettingsPage::section*` / `section_with_header` / `composite_section` 构造，且 `SettingsRenderHooks` 的 `render_slot`（含 `PageTopBanner`）/ `render_custom_module` / `render_subpage` 均强类型接收 `&mut SettingsPage`（顶部横幅经 `SettingsPage::banner_block` / `alert` / `banner` 渲染于滚动区首部）。
- [ ] **卡片基准尺寸**：内容列限宽 **`1000px`**（内填充 `998px`），圆角 **`4px`**，描边 **`1px`**；标准卡最小高 **`69px`**，含 `ToggleSwitch` 卡 **`70px`**（仅当文案超 2 行自然增高，如 3 行 `81px`）。
- [ ] **显式图标槽位与左对齐基线裁决优先级**：带前置图标时图标槽 `24×20px`（位图 `24×24px`）位于 `dx = 17px`，文案左缩进 **`59px`**；无图标纯文本卡片文案直接左对齐 **`17px`**（绝不为无图标行保留空白缩进）。**裁决优先级**：**同卡片或紧邻同组内严禁混排带图标行（`dx = 59px`）与无图标行（`dx = 17px`）**；若确需纯文本摘要行，应单独成节或独立摘要卡，否则统一补齐 L3 单色线框图标以对齐 **`59px`** 基线。
- [ ] **高条目数同构子列表默认收起**：规则、镜像源、端点等超过舒适展示量的同构子列表（建议 **`>= 5` 条**）必须默认收起于 `SettingsExpander` 折叠卡片中，头卡仅展示条目计数与状态摘要，禁止默认全展开霸屏。
- [ ] **卡片标题与操作按钮文案去重**：卡片标题表达配置对象或能力（名词短语），右侧按钮表达具体动作（动词短语），严禁完全重名（如标题「连通性自检」+ 按钮「连通性自检」）。
- [ ] **折叠展开体单外框与 `1px` 接缝**：`SettingsExpander` 由外层单一容器承载唯一 `1px CARD_BORDER`、`[4, 4, 4, 4]` 圆角、`NodeFlags::CLIP` 裁剪与 `gap(0.0)`，内部头卡（`CARD_BG`）与展开体（`EXPANDER_CONTENT_BG`）不重复绘制各自四边 `1px` 外描边（彻底杜绝交界 `3px` 暗带）；严格维持头卡高 **`68px`**（含开关 `70px`）+ 头体交界唯一一条 **`1px` 全宽无缩进分隔线** + **`50px`** 标准子行（左缩进 **`59px`** 与头卡标题严格齐平）。
- [ ] **多行卡片与展开体统一 `1px` 清晰硬边分隔线**：普通多行 `SettingsCard` 与 `SettingsExpander`（头体交界及子行间）一律统一消费 `Token::SETTINGS_CARD_DIVIDER` + `PrimType::Line` + `PrimFlags::NO_AA` 绘制全宽 `1px` 硬边分隔线（Dark 含不透明与 Mica 透明档位合成命中 `#1D1D1D`，Light 命中 `#E5E5E5`，HighContrast 保持高对比可见），在 `100% / 125% / 150% / 200%` 缩放及滚动/展开动画态下强制物理像素整数对齐与物理高度 `>= 1px` 锐利不发虚；通用非卡片分割线 `DividerDesc::rule()` 继续消费 `Token::DIVIDER`，不混用。
- [ ] **设置卡片右侧双基线与右侧槽位语义标准宽（ADR-0079 / ADR-0142）**：Standard 密度宽屏（`>= 440px`）下，普通 `SettingsCard`、`SettingsListItemCard`、`full_width_card` 右侧控件统一贴齐距卡右 **`17px`**（`SETTINGS_TRAILING_INSET`，不再因同页存在折叠卡而左移）；带尾随 `32×32px` 箭头的 `SettingsExpander` 头部、`drill_in_card` 与展开子行（`in_expander`）保持距卡右 **`45px`**（`SETTINGS_TRAILING_EXPANDER_INSET`，与箭头热区保持 **`4px`** 安全间隙且无垂直分割线）；`Compact` 密度与 `< 440px` 窄屏回流保持 **`16px`**。设置右侧槽位未显式指定宽度的控件自动收敛至语义标准宽：`Select`/`Combobox` **`200px`**（`SETTINGS_SELECT_WIDTH`，触发器超宽省略不压盖箭头且弹层按最长实测项解耦并靠右向左延展防越界）、`Slider` **`180px`**（`SETTINGS_SLIDER_WIDTH`）、`TextInput` **`200px`**（`SETTINGS_INPUT_WIDTH`）、带文案 `Button` 最小宽 **`90px`**（`SETTINGS_BUTTON_MIN_WIDTH`）。
- [ ] **折叠卡头悬停物理零扩缩**：悬停物理宽高变化严格 **`0×0px`**（`0ms` 瞬切）；深色模式感知的 `+2px` 是 `1px` 外描边由 `#1D1D1D` 点亮至 `#303030`（L/R/B）/ `#353535`（Top）的光学效果，展开箭头按钮无独立悬停底框。
- [ ] **双主题亮度方向正确**：
  - 浅色中性控件：Hover 变暗、Pressed 更暗；浅色 `AccentButton` 反向（Hover/Pressed 变亮）。
  - 深色中性控件：Hover **变亮**、Pressed **比 Rest 更暗**；深色 `AccentButton` 反向（Hover/Pressed 变暗）。
- [ ] **祖先悬停冒泡边界**：鼠标悬停在**可点击钻入卡**或**折叠展开卡头**的子控件（如 `ToggleSwitch`）上时，父卡片必须同步进入 Hover 态；悬停在**静态承载卡**的子控件上时，父卡片严禁高亮。
- [ ] **`ToggleSwitch` 零裁剪**：视觉轨道 **`40×20px`**（`r = 10px`），旋钮 Rest `12×12` / Hover `14×14` / Pressed `17×14`；布局安全包围盒必须 **`>= 42×22px`**（保留 `>= 1px` 抗锯齿出血），避免边沿被裁切。
- [ ] **严禁手写「展开」文字按钮**：原地展开必须使用标准 `SettingsExpander` + `32×32px` 尾随箭头（`v`/`^`），禁止用次级文字按钮替代折叠交互。
- [ ] **耗时操作进度与实时已耗时反馈**：设置页内所有耗时操作（扫描、导入导出、迁移、索引、远程拉取、更新检查等）必须尽可能提供可见进度（`ProgressBar` / `ProgressDesc::circular` + 计数/百分比/阶段）；实在无法估算总量时，也必须展示旋转加载指示器（`ProgressRing` / 不确定进度，运行态卡片槽位优先使用 `SettingsIconSlot::spinner()` 替代静态警告角标）+ **实时已耗时（elapsed time）**，严禁静止无反馈假死态。
- [ ] **长路径/命令模板全宽输入**：长路径、命令模板或超宽字符串禁用 `200px` 单行窄槽，必须使用全宽输入行并配浏览选择入口。
- [ ] **开关状态文案一致性与同域单一入口**：开关旁状态文案统一为 `开/关`（禁混用功能名/动作词）；同行辅助按钮与开关保持清晰边界与间距；同域设置保持单一入口，杜绝连续重复空态卡。

## 设置信息架构与三级渐进折叠行为模型（随功能扩张向 Windows 11 演进）

设置中心的扩展必须严格遵循「**扁平低噪侧栏 + 右侧按密度渐进折叠**」行为模型，确保小应用轻量直达、大应用平滑演进为 Windows 11 式的清晰多级结构，永不退化为 15+ 项碎片侧栏或超长瀑布流页：

| 层级 | 承载对象 | 容量预算与触发边界 | 典型例子 |
| :--- | :--- | :--- | :--- |
| **L1 扁平侧栏（顶级能力域）** | 粗粒度完整能力域（图标 + 短词，**零侧栏分组小标题**） | 舒适 **6–10 项**，硬上限 **`<= 12` 项**；仅允许语义区段间 `9px` 细分隔线（自动去孤儿） | 常规与外观、语言与区域、核心工作域、隐私与存储、高级与集成、网络与代理、提示与行为、更新 |
| **L2-A 页内直接卡片 & `SettingsExpander`** | 高频核心开关/选择器（直接静态卡）与 1–6 条强关联微调/同构列表（`SettingsExpander`） | 单页推荐 **`<= 2–3` 分节**、单节 **`<= 5–6` 卡**（ADR-0160）、整页顶层卡片 **`<= 10–12` 张**；同构子列表 `>= 5` 条默认收起 | 主题/强调色、基础偏好、防抖微调、少量关联子开关 |
| **L2-B 钻入卡（`>`）→ 二级子页** | 独立重子模块、低频专业配置、含独立列表/键位表/连接表单的子域 | **触发阈值（满足任一即升格为二级跳转卡）**：① 子模块独立配置 **`>= 6` 项**或含独立列表/表单；② 合入后所属 L1 页将超 **3 分节或 10–12 张顶层卡**；③ 侧栏将超 **10–12 项** | 网络下的代理/镜像源/高级网络、外观下的背景/显示与字体、快捷键表、MCP 服务、系统集成、独立解码/查看器配置 |

**演进与验收铁律**：
1. **默认不无谓跳转，超阈值果断钻入**：功能尚少时优先用 L2-A（直接卡片 / `SettingsExpander`）减少来回跳转（pogo-sticking）；一旦单域变重或汇聚 3+ 个独立重子模块，L1 页收敛为 Windows 11 式总览 Hub（顶部可选无框状态摘要/高频总开关 + 正文 3–6 张钻入卡或开关钻入复合卡），重内容下沉至带「返回按钮 + 面包屑」的二级子页。
2. **搜索直达二级子页（Mandatory Deep-Linking）**：凡收拢进二级子页或 `SettingsExpander` 的设置项，**必须**在 `SettingsSearchIndex` 中登记精确 `subpage_id` 与双语关键词，确保顶部「查找设置」搜索任意子项时一键直达目标二级页，零可发现性损耗。
3. **新增设置自检顺序**：新增设置项时依次判定——① 能否归入现有 L1 域页的现有分节/折叠卡？→ ② 超出单页密度预算则在该 L1 域页内新建钻入卡 + 二级子页 → ③ 仅当出现全新正交顶层域且总侧栏项数仍在 `<= 12` 预算内时，才允许新增 L1 侧栏项。

## 组件选型决策树

```text
该设置项的交互职责是什么？
├── 跳转到独立二级子页 / 相关设置 / 外部应用
│   ├── 纯导航跳转 ────────────────────────► 钻入卡（Drill-in Card：整卡可点 + 尾随 > 或 ↗）
│   └── 高频总开关 + 点卡片进二级子页 ──────► 开关钻入复合卡（ToggleSwitch + 4px + >，祖先悬停冒泡）
├── 在当前页原地展开 1–6 条关联子项 / 键值属性表 / 色板缩略图
│   ├── 纯展开（无头卡主控件）──────────────► SettingsExpander（单外框 + 68px 头卡 + 1px 硬边全宽线 + 50px 子行）
│   └── 头卡带总开关 / 下拉 / Copy 按钮 ────► 复合 SettingsExpander（内联控件左移 28px + 4px + 32×32 箭头，无竖线）
├── 列表条目含 2+ 辅助操作（高级选项/卸载/移动等，不需二级页）
│   └── 列表行 + 尾随 40×40px 三点按钮 ─────► 三点 MenuFlyout 卡片（严禁在行内堆砌多个按钮或“展开”文字钮）
└── 当前页直接完成单控件配置（Toggle / ComboBox / Slider / 单一主按钮）
    └── 静态承载卡（Static Host Card：卡片自身不可点、不响应 Hover、不冒泡）
```

## 四层图标边界速查

| 图标层级 | 允许出现的位置 | 严禁出现的位置 | 槽位与左缩进 |
| --- | --- | --- | --- |
| **1. 全彩色图标** | 左侧 `NavigationView` 顶级导航轨（`16–20px`）、页顶 Hero 状态图（如更新 `96×96px`）、第三方应用/扩展列表品牌图标（`24×24px`） | **严禁**用于页面正文标准 `SettingsCard` / `SettingsExpander` 行 | 列表项 `24×24px`，正文 `dx = 59px` |
| **2. 单色 + 彩色状态徽章** | 实时健康/安全监测类卡片（如安全保护区：单色 `20px` 底图 + `12×12px` 语义徽章 `#128B44` / `#FDC214` / `#D82429`） | 普通功能分类或静态配置行 | 组合 `23×24px`，正文 `dx = 59px` |
| **3. 单色 Fluent 线框（默认）** | 绝大多数标准 `SettingsCard`、`SettingsExpander` 与页脚辅助链接（`16×16px`） | 无（系统默认层级） | 槽位 `24×20px`（`dx = 17px`），正文 `dx = 59px` |
| **4. 无图标（纯文本）** | 顶部整句行动横幅卡、设备/账户状态摘要卡、子节内独立滑块/开关行 | 与同组带图标卡片混排导致标题参差不齐时 | 无槽位，正文直接 **`dx = 17px`** |

- [ ] **极简冻结标题头红线与滚动区页尾动作区（ADR-0138 / `#2121`）**：滚动容器外部上方的冻结标题头严格仅保留单行大标题（顶层模块页 / 全页搜索结果页）或「返回按钮 + 面包屑大标题」（二级子页），严禁放置副标题、操作按钮槽、横幅或吸顶预览卡；单页重置与脏态指示统一收口至滚动区底部的标准页尾动作区（`SettingsPageFooterActionsConfig`），全局导入/导出/全部重置默认关闭并支持通过可复用卡片组 `render_settings_backup_and_reset_section` 按需挂载至存储/运维模块；本页/全局重置一律经标准化二次确认弹窗（不透明实体表面、`show_severity_badge(false)`、默认焦点落于 `Cancel`、中性文案），严禁静默覆盖或裸红字警告。
- [ ] **`SoftRestart` 三态提交栏、`PageTopBanner` 与未知字段首告弹窗**：修改 `SettingEffectLevel::SoftRestart` 项必须在滚动区首部（冻结标题头下方、模块正文之前）渲染三态提交栏并随正文自然滚动（`Pending` 待重启：`Restart now / Later / Revert`；`Deferred` 已推迟克制提示；`Applied` 已应用可关闭确认条）；宿主顶部状态/暂存横幅统一经 `SettingsExtensionSlot::PageTopBanner` 渲染于其后；首次加载含未识别键的配置时弹出一次性未知字段告警弹窗，确认后同会话不再重复打扰且底层无损保真。

## 统一声明式设置交互规范（ADR-0138）

### 1. 极简冻结标题头与滚动区页尾动作区

顶层模块页、二级子页与全页搜索结果页共享内容区顶部唯一的极简冻结标题头容器（位于 `content_transition_host` 与滚动容器之外，仅含单行 `PAGE_TITLE` 大标题或「返回按钮 + 面包屑」），零副标题、零操作槽、零横幅、零预览卡，彻底消除滚动假底错觉。

模块描述文字（`module_subtitle`）与全页搜索命中摘要紧随滚动区首部横幅位点之后渲染并随正文自然滚走；页尾动作区统一位于滚动容器底部，按 `SettingsPageFooterActionsConfig` 依次排布（具体徽章/按钮样式变体与排布以 `crates/unbound-settings/src/view/header.rs` 为唯一真相源）：

| 槽位元素 | 默认显隐 | 启用条件与语义 |
| --- | --- | --- |
| **脏态徽章（`Unsaved`）** | `show_dirty_badge = true` | 仅当 `SettingsStore::is_dirty()` 为 `true` 时显现，防抖写盘完成后自动消退。 |
| **本页重置（`Reset page`）** | `show_page_reset_button = true` | 仅当前页存在非默认项时启用；统一覆盖内置、复合与自定义模块，点击后打开标准化二次确认弹窗，绝不直接清空。 |
| **配置导入（`Import`）** | `show_import_button = false` | 默认关闭，避免污染每个普通设置页；推荐通过可复用标准卡片组 `render_settings_backup_and_reset_section` 按需挂载至存储/运维类模块，或显式开启页尾开关。 |
| **脱敏导出（`Export`）** | `show_export_button = false` | 默认关闭（触发脱敏导出，默认剥离全部 `sensitive = true` 凭据字段）；推荐挂载至存储/运维类模块。 |
| **全部重置（`Reset all`）** | `show_reset_all_button = false` | 默认关闭防误触；经页尾或可复用备份重置卡片组开启时均须走标准化二次确认弹窗。 |

### 2. `SoftRestart` 三态提交栏与 `PageTopBanner`（滚动区首部）

位于滚动容器最顶部（紧接冻结标题头下方，随页面内容自然滚动，无待重启项或无内容时均零高度），依次承载内置 `SoftRestart` 三态提交栏与宿主 `SettingsExtensionSlot::PageTopBanner`（经 `SettingsPage::banner_block` / `alert` / `banner` 受控原语渲染），依据 `SettingsStore::requires_soft_restart()` 与 `SettingsViewState` 严格呈现三态：

1. **`Pending`（待重启）**：存在未应用的 `SoftRestart` 变更时展示，包含受影响项计数摘要与三个标准动作——主操作（立即重启）、次操作（推迟至 `Deferred`）、撤销操作（回滚全部待重启项至变更前值）；具体按钮文案与 `ButtonVariant` / `BadgeVariant` 变体以 `crates/unbound-settings/src/view/declarative.rs` 为唯一真相源。
2. **`Deferred`（已推迟）**：用户点击 `Later` 后收敛为克制单行提示条，保留快速 **`Restart now`** 入口而不阻断浏览。
3. **`Applied`（已应用）**：软重启/重加载完成后展示可关闭的轻量成功确认条，点击关闭即归零隐藏。

### 3. 未知字段首次告警弹窗与标准化二次确认弹窗

- **未知字段首次告警弹窗**（实现与键值真相源见 `crates/unbound-settings/src/view/overlays.rs` 与 `keys.rs`）：当 `UnknownFieldsReport` 非空且尚未确认时弹出一次，列出未识别键名与保留说明（告知用户原字段将无损保留、不会被静默丢弃），仅提供中性确认按钮关闭。
- **标准化二次确认弹窗**（实现与键值真相源见 `crates/unbound-settings/src/view/overlays.rs` 与 `keys.rs`）：用于本页重置、全局重置等破坏性操作，必须同时满足四项硬规约：
  1. **不透明实体表面**：弹层容器填充实体背景令牌（严禁半透明透底导致正文文字穿透干扰阅读）；
  2. **禁用严重度图标徽章**：显式调用 `show_severity_badge(false)`，避免大号红/黄惊叹号制造视觉噪音；
  3. **安全默认焦点**：初始键盘焦点强制落于 **`Cancel`** 按钮，防止连按 `Enter`/`Space` 误确认；
  4. **中性本地化文案（i18n）**：标题、正文与按钮使用遵循当前应用语言（i18n）的客观克制中性表述，禁止硬编码异语种主文案，避免情绪化或恐吓式措辞。

### 4. 声明式 Schema 表单控件映射规范（`ControlSpec`）

`render_declarative_module_definitions` 按每条 `SettingDefinition::control_spec` 自动生成标准 Win11 设置卡片，并统一在标题右侧呈现非默认指示圆点（`declarative_modified_dot_key`）与单项重置按钮（`declarative_item_reset_key`，受 `ResetScope::allows_item_reset()` 控制），通过 `sync_declarative_controls_from_store` / `sync_declarative_inputs_to_store` 依据 `store.revision()` 双向同步：

| `ControlSpec` 变体 | 渲染控件 | 交互与值写回规则 |
| --- | --- | --- |
| `Toggle` | `SwitchDesc`（`>= 42×22px` 安全盒） | 点击经 `SettingsActionDecoder` 离散写回 `Bool`。 |
| `Select { options }` | `SelectDesc`（下拉选择器） | 选项变更离散写回 `String` 并校验 `EnumValues`。 |
| `Slider { min, max, step, unit }` | `SliderDesc` + 单位读数 | 拖拽按 `step` 吸附并连续防抖（`WriteUrgency::Continuous`）写回 `Int`/`Float`。 |
| `NumberInput { min, max, step, unit }` | `TextInputDesc` + `-`/`+` 步进钮 | 校验有限数值并按 `IntRange`/`FloatRange` 钳制。 |
| `TextInput` / `SecretInput` | `TextInputDesc`（`SecretInput` 启用掩码） | 实时同步文本；`sensitive = true` 时导出自动脱敏。 |
| `ColorPicker` | `HexColorSwatchWidget` + `TextInputDesc` | 支持 `#RRGGBB` 解析与预览色块同步。 |
| `PathPicker { directory }` | `PathPickerDesc`（文件/目录选择） | 路径变更写回 `String`。 |
| `KeybindingRecorder` | 键位录制动作按钮 | 发射 `DeclarativeActionTriggered` 交由快捷键录制流或宿主处理。 |
| `Custom { widget_id }` | `SettingsRenderHooks` 自定义钩子 | 保留卡片外框与重置元信息，由宿主接管右侧控件区。 |

## 防逃逸门禁要点

1. **禁止业务侧手写裸布局与绕过强类型容器**：设置页必须消费强类型语义容器族（`SettingsPage` / `SettingsSection` / `SettingsCardGroup` / `SettingsCard` / `SettingsExpander`，已移除 `DerefMut`、`settings_group_header` 与 `settings_card_stack` 逃生舱），非设置页分节统一使用 `SectionStack` + `SectionDensity`；禁止在 `.gap(0.0)` 或等距 `col_stretch` 中手拼分节标题与卡片（受 `check_section_spacing_hygiene.py` 与无头 `check_section_spacing` 不变量双重门禁守卫）。
2. **禁止跳过主题 Token 硬编码颜色**：明暗表面、描边、悬停态、设置卡片分隔线（`Token::SETTINGS_CARD_DIVIDER`）与强调色必须走语义 Token，并核对深色中性控件「Hover 亮、Pressed 暗」与 `AccentButton` 反向契约。
3. **单向隔离铁律**：`unbound-ui` 内任何设置组件、技能、示例与测试严禁耦合或提及具体下游业务应用名称。

## 主题参考文档（按需深读）

- [布局与几何度量（layout-metrics.md）](references/layout-metrics.md)：卡片尺寸、`3px/5px` 间距真相、分节节奏、右侧双基线（普通卡 `17px` / 折叠卡与展开子行 `45px`）与右侧槽位标准宽阶梯、单外框展开体与 `1px` 硬边分隔线、设置侧栏 `12px` 对称边距与头部齐平及明暗色值总表。
- [交互状态与微行为（interaction-states.md）](references/interaction-states.md)：浅/深双主题 `Rest -> Hover -> Pressed` 亮度矩阵、折叠卡头 `0×0px` 与描边点亮、祖先悬停冒泡、`ToggleSwitch` 几何与零裁剪。
- [组件选型与反模式（component-patterns.md）](references/component-patterns.md)：6 类核心卡片模式、复合热区切分规则与禁用反模式清单。
- [四层图标与槽位规范（iconography.md）](references/iconography.md)：全彩色 / 单色+状态徽章 / 单色线框 / 无图标决策矩阵、色值与精确槽位像素。
- [页面范式与弹窗例外（page-archetypes.md）](references/page-archetypes.md)：系统总览、个性化实时预览、应用/扩展双行工具栏与三视图、更新 Hero 状态页、弹窗紧凑外边距例外。