# WinUI 3 Fluent 控件设计规律（外观与行为）

> **规范状态**：**终版固化（Finalized）**<br/>
> 全量 133 个目录变体（70 个 WinUI 3 基准对齐控件 + 20 个 Community Toolkit 扩展控件 + 43 个 Unbound 自有独有控件）已完成 Fluent 设计规律同化、多后景材质适配、控件能力边界编译期声明、浮层硬门禁与自动化合规看守。

本技能用于将从 **WinUI 3 基准对齐控件**（经过 `showcase --parity-run` 像素差分校准）与多后景材质体系中提炼出的视觉和行为规律，体系化地应用到所有组件——尤其是 Win11 官方不存在的 **Unbound 自有独有控件**（见 `docs/winui3-control-inventory.md` 第五节）。

## 核心工作流

### 阶段 A：从已对齐的基准控件中提炼规律（总结沉淀）

每完成一批基准对齐控件（如输入类、选择类、浮层类、导航类）的像素级校准，必须向 [REFERENCE.md](./REFERENCE.md) 回填以下六个维度的实测不变量：

1. **薄纱表面阶梯（Elevation & Veil Layering）**：在纯色、标准云母、云母变体与亚克力底板上，`Rest -> Hover -> Pressed -> Disabled` 四态的填充 Token 与线性空间 alpha 换算规律（`veil()` / `light_base_veil()`）。
2. **微描边与高光方向（Elevation Border & Bottom Accent）**：Win11 按钮/下拉框的微高光描边（浅色底边加深、深色顶边提亮）与输入框底部强调线（未聚焦 `1px` 次级线、聚焦 `2px` 强调色底边）的绘制规律。
3. **几何尺寸与圆角阶梯（Geometry & Corner Radius）**：标准控件高度（`32px`）、紧凑高度（`24px/28px`）、内边距非对称基线补偿（如 `11, 5, 11, 6`）、控件内圆角（`4px`）与容器/浮层外圆角（`8px`）。
4. **排版与字阶（Typography & Baseline）**：正文字号（`14px`）、辅助/表头字号（`12px`）、标题字号（`16px/20px`）及与图标并排时的 `8px` 间距。
5. **状态机与指针/键盘交互规律（Interaction & Focus）**：
   - 瞬态由路由器派生（`PointerPhase::Idle / Hovered / Pressed`），严禁落入持久布尔值；
   - 按下时的微缩反馈（如 `ToggleSwitch` 旋钮拉长、`Button` 文本/图标压暗或位移、指示条收缩）；
   - 键盘焦点环（外扩 `3px`、`2px` 宽 `Token::FOCUS_RING`）。
6. **物理弹簧动效（Spring Motion）**：无超调临界阻尼弹簧参数，确保所有开关、滑块、展开面板与独有工作台组件手感如出一辙。

### 阶段 B：将规律应用到 Unbound 自有独有控件与浮层控件（迁移巡检）

在新建或改造任何 **Unbound 自有独有控件**（如 `NodeGraph`、`CurveEditor`、`TimelineTrack`、`CommandPalette`、`Dock`、`PropertyGrid`、`PinInput`、`QueryBuilder` 等）、浮层类控件或扩展既有目录控件时，逐项执行以下检查清单：

- [ ] **禁止硬编码 RGB 颜色**：所有图元必须绑定 `unbound_theme::Token`，保证浅色 / 深色 / 高对比度三套主题切换零重排、零实例重传。
- [ ] **同构子部件复用同一规律**：
  - 凡是“可点击触发器/胶囊”（如 `ShortcutBar` 键帽、`AddressBar` 分段、`QueryBuilder` 算子按钮），其四态填充与描边必须与 `Button (Secondary/Subtle)` 规律一致，圆角固定 `4px`。
  - 凡是“可输入/可聚焦槽位”（如 `PinInput` 单元格、`HotkeyInput` 录制框、`PropertyGrid` 数值格），必须遵循 `TextBox` 的 `CONTROL_FILL` 背景与聚焦底部 `2px` `PRIMARY` 强调线规律。
  - 凡是“浮层 / 浮动面板 / 画布工具栏 / HUD”（如 `Flyout`、`MenuFlyout`、`CommandPalette`、`CanvasToolbar`、`TaskHud`、`Tooltip`、`FloatingSurface`），外框圆角必须为 `8px`（`ACRYLIC_OVERLAY_RADIUS`），底板**必须**经由 `SurfaceChrome::overlay` 渲染（自动承载 `CARD_BORDER` 微描边、解析阴影阶梯与全局 `SurfaceStyle` / 应用内亚克力两 Pass 合成），严禁手写 `Token::OVERLAY_BG`、`Token::SURFACE_RAISED`、独立 `BackdropRequest` 或裸固定透明度。
  - 凡是“行列表/树表/时间轴轨道”（如 `TreeTable`、`TimelineTrack`、`TerminalView`），行高、悬停薄纱（`Token::HOVER`）与左侧 `3px × 16px` 选中指示条（Selection Pill）必须与 `NavigationView` / `ListView` 对齐。
- [ ] **浮层制造硬门禁（ADR-0060 / 0069 / 0085 / 0100 / 0106 / 0109 / 0118 / 0126）**：
  - **统一浮层通道与五段式 `ZBand`（ADR-0060 / ADR-0126）**：所有内置弹层与顶层界面必须经 `OverlaySurface` / `OverlayManager` 发射并落入 `ZBand::{WindowOverlay, Popup, Modal, TopMost}`；常驻/半常驻悬浮面必须使用 `FloatingSurface`（`OverlayKind::FloatingChrome`）并保证 `blocks_tooltips() == false` 与 `blocks_sibling_wheel() == false`；严禁在 `WidgetOutput::primitives` 中以 `desc.z + 偏移` 内联弹层，严禁回流遗留 `FLOATING_ACRYLIC_Z_BASE`。
  - **材质与两 Pass 合成（ADR-0069 / ADR-0085）**：所有浮层底板一律走 `SurfaceChrome::overlay`，统一响应 `SurfaceStyle::{Acrylic, Translucent, Solid, Flat}` 及高对比度/无透明自动降级；拖拽或缩放过渡帧通过 `SurfaceOverride` 跳过模糊 Pass。
  - **自适应高度、三档内边距与正交避让（ADR-0100 / ADR-0106 / ADR-0126）**：统一消费 `OverlayPaddingPreset::{None, Compact, Comfortable}` 与 `FlyoutSizing` 单帧自适应测量，严禁硬编码经验高度上限（`320/340/360/520dp`）或暴露旧非自适应定位原语；同层常驻悬浮面按需组合 `AvoidanceSession` 与 `IdleAutoHideController`（隐藏态零命中穿透）；入退场声明 `OverlayMotionKind` 并在 `reduced_motion = true` 下退化为 `0ms` 瞬切。
  - **模态、抽屉、键盘会话与可调尺寸作用域（ADR-0087 / ADR-0109 / ADR-0113 / ADR-0118）**：左右停靠抽屉必须收敛为 `StandardModal` 停靠变体；模态与抽屉强制执行 `FocusTrapLevel::Modal`、焦点归还、`EscapePolicy::{Dismiss, StrongModal}`、`DefaultActionPolicy::{None, Confirm, CancelSafe}`、自动 `BringIntoView` 与活动模态背景无障碍裁剪；可拖拽调尺寸浮层必须通过 `ResizableSpec` 显式声明 `UiStateScope`（严守框架零磁盘 I/O，ADR-0062）。
- [ ] **全框架三类通用控件尺寸契约与四层宽度优先级（ADR-0142）**：严格遵守「外部布局显式宽 > 描述符显式宽 > 设置右侧槽位默认标准宽 > 控件通用内置策略」，显式窄宽绝不被 `intrinsic_size` 的 `.max()` 撑破；① **编辑/数值/只读容器型**（`TextInput` `200px`、`ReadOnlyInput` `220px`、`NumberInput` `120px`、`Slider` `160px`）严禁随值或输入动态缩放；② **离散选项型**（`Select`/`Combobox` 全量候选项真实文本测量 `FitLongestClamped [140, 260]`、统一 `32px` 高度、窄宽省略不压盖箭头、弹层宽度解耦并靠右向左延展防越界；`Switch` 取开/关标签最大宽）切换选项零抖动；③ **动作按钮型**（`Button`/`ToggleButton`/`SplitButton`）内容自适应 + 最小宽下限。
- [ ] **24 态图元数恒定（Stable Shape）**：同一组件在（Idle / Hovered / Pressed）×（Unfocused / Focused）×（Enabled / Disabled）×（Unselected / Selected）共 24 种控制状态组合下，发射的图元数量必须恒定（仅改变 Token、透明度或几何坐标），确保增量 diff 零抖动。
- [ ] **能力边界维度核对（溢出 / 截断 / 空态 / 键盘 / 贴边翻转，ADR-0031）**：
  - 在 `crates/unbound-widgets/src/canonical.rs` 为该 `WidgetCatalogId` 显式声明 `WidgetCapabilities`（无通配符穷举 `match`）；
  - **溢出策略（`OverflowStrategy`）**：明确裁决 `None`、`OverlayScrollbarVertical`、`OverlayScrollbarBoth`、`TabStripButtons`、`MenuOverflowPopup` 或 `ExternalScrollView`；凡接入按需叠加滚动条（`emit_scrollbar`）的组件，必须满足「未溢出 = 0 滚动条图元与 0 命中区；溢出 = 产出可见滚动条图元与轨道/滑块命中区」并补入运行期参数化契约测试；
  - **文本截断**：声明 `text_elidable` 的标签与行项在窄宽度下须正确省略或裁剪，不得溢出邻接列或容器边界；
  - **空态表现**：空数据/零项场景不 panic、不渲染残影或悬空滚动条；
  - **键盘可达性**：交互控件完整覆盖焦点环、方向键/激活键/Esc 导航契约；
  - **贴边翻转**：声明 `overlay_flippable` 的浮层/菜单/提示框在贴近视口边缘时必须自动翻转或夹紧在安全区内。
- [ ] **动作按钮加载态规律（Zero Layout Shift）**：动作按钮进入加载态插入 spinner 时，必须预留固定占位或锁定运行期按钮宽度（严禁因 spinner 出现撑宽按钮并推挤邻接控件）；spinner 与按钮文本间距统一 **`6–8px`**，禁止紧贴文字或压迫内边距。
- [ ] **工具栏同级按钮视觉一致性**：同一工具栏或按钮组内，同级次要动作必须使用一致的视觉变体（统一描边 `Standard` / `Secondary` 或统一无框 `Subtle` 并以分隔/分组区分层级），严禁无主次语义差异地混排。
- [ ] **多行 `InfoBar` 溢出规律**：承载错误或诊断信息的 `InfoBar` 严禁对多行日志做垂直或水平硬裁切；长技术细节须支持自动换行或默认折叠展开（并配一键复制入口）。
- [ ] **行内尾随多控件防误触与异常态反馈**：行尾同时出现动作按钮、开关与折叠箭头时，必须保证清晰的安全间隙与独立热区（不重叠、不连带触发）；异步动作按钮须在原地或关联状态处给出完成/不可达/失败的即时反馈。
- [ ] **动画中间帧几何不变量（Animation Mid-Frame Geometry Invariants）**：凡声明 `animates_geometry: true` 的组件（如 `NavigationView` 折叠展开、`ToggleSwitch` 旋钮、`Expander` 面板等），必须在过渡动画的任意中间采样点保持图标、选中指示条与子元素几何连续、无瞬时跳变、无越界裁剪，并由自动化测试覆盖关键中间帧。

### 阶段 C：自动化合规巡检与终版固化（Finalized）

阶段 B 的清单已全面机械化看守，以下编译期门禁、静态脚本与契约测试在每次 `just check` / `just test-fast` 或 CI 校验时自动执行，确保规律零回退：

| 门禁 / 测试 | 覆盖内容 | 固化状态 |
| --- | --- | --- |
| `canonical::WidgetCapabilities`（编译期穷举） | 全部 133 个 `WidgetCatalogId` 无通配符穷举声明 `OverflowStrategy` 及能力维度，新增控件漏声明直接触发 `E0004` | 已固化看守 |
| `tests/integration/capability_scrollbar_contract.rs` | 自动遍历所有声明 `OverlayScrollbar*` 的目录组件及 `VirtualGrid`，双态断言未溢出零滚动条图元/命中区、溢出产出可见滑块与轨道/滑块命中区，并排除 `TabView`（`TabStripButtons`） | 已固化看守 |
| `tests/integration/navigation_view.rs` | 动画中间帧几何不变量（折叠/展开全程图标与指示条零跳变）及 Left 窗格溢出按需滚动条契约 | 已固化看守 |
| `tests/integration/stable_shape.rs` | 全部 133 个目录组件（含 43 个自有独有控件）在 24 种 `ControlState` 组合下图元数量严格恒定 | 已固化看守 |
| `tests/integration/pilot_geometry.rs` | 试点基准控件与标准输入行的 `32px` 高度、`4px` 圆角、`ToggleSwitch(Header)` `53px` 尺寸 | 已固化看守 |
| `tests/integration/control_sizing_contract.rs` | 全框架三类通用控件族尺寸契约、四层宽度优先级、UTF-8 真实测宽、窄宽省略与弹层靠右防越界及 Zero Layout Shift 不变量（ADR-0142） | 已固化看守 |
| `tests/integration/fluent_conformance.rs` | 43 个自有独有控件的分类与计数（43 个 `Exclusive`）、零硬编码颜色构造、生产代码圆角字面量仅允许 `0/4/8` | 已固化看守 |
| `unbound-widgets` `overlay` 契约单测 + `unbound-app` `floating_surface_contract.rs` / `standard_dialogs_contract.rs` | `FloatingSurface` 非阻断（Tooltip 与兄弟滚轮共存）、`OverlayPaddingPreset`、`OverlayMotionKind` 减弱动效退化、`AvoidanceSession` / `IdleAutoHideController`、模态/抽屉 `EscapePolicy` 与 `DefaultActionPolicy` 契约 | 已固化看守 |
| `scripts/check_overlay_hygiene.py` + `scripts/check_popup_adaptive_height.py` + `scripts/check_design_guide_sync.py` | 静态拦截遗留 `FLOATING_ACRYLIC_Z_BASE`、核心浮层材质旁路与弹窗经验高度上限，校验设计指南路由、链接与 `canonical.rs` 控件名实时同步 | 已固化看守 |

巡检结果以 `cargo nextest run -p unbound-widgets`、`cargo nextest run -p unbound-app --test integration` 与静态校验脚本为准；新增控件或修改既有控件时必须让上述编译期门禁、集成测试与静态检查 100% 通过，并对照 [REFERENCE.md](./REFERENCE.md) 第 7–8 节的规约执行验收。


### 阶段 D：Windows 11 设置页设计规范索引

Windows 11 设置界面的全部实测像素度量、分节与卡片间距、折叠展开体几何、双主题悬停亮度方向、祖先悬停冒泡、四层图标着色边界、组件选型决策树及页面范式，已独立沉淀为权威技能 **[`win11-settings-design`](../L2-scenarios/win11-settings-design.md)**（基于 Win11 24H2 / Build 26100 逐像素调查报告 `#1044`–`#1048` 汇总）。

所有设置页面与设置容器开发必须遵守以下分工：

- **设置页布局、交互微行为、图标分层与组件选型**：以 [`win11-settings-design`](../L2-scenarios/win11-settings-design.md) 为唯一真相源，严禁在业务侧手写裸卡片间距、隐式空白图标缩进或文字“展开”按钮。
- **通用 WinUI 3 控件 Token、`Stable Shape`、浮层硬门禁与能力边界门禁**：仍以本技能阶段 A–C 及 [REFERENCE.md](./REFERENCE.md) 为准。
- **响应式壳层与缩放标度**：统一消费框架设置页脚手架与侧栏导航（窄窗自动折叠，可读列限宽 `1000px`），界面缩放保持 `100% ~ 350%` 9 档（禁止低于 `100%`）。

## 详细数值与映射参考

具体的 Token 映射表、WinUI 3 XAML 资源对照表、浮层表面/内边距/动效/交互契约表、几何常数与自有组件映射矩阵见 [REFERENCE.md](./REFERENCE.md)。