# 界面、产品体验与三平台适配

规划第 3、4 项的本轮实现、测量与剩余实机验收见 [UI-PRODUCT-VALIDATION.md](UI-PRODUCT-VALIDATION.md)；macOS 安装包、升级与卸载的验证见 [RELEASE-PACKAGING.md](RELEASE-PACKAGING.md)。

结果列表已改为 32 逻辑像素的紧凑单行：文件名、目录和大小并排显示，长文字省略，完整路径可在悬停提示和底部详情查看。文件名模式原为 58 px，相同列表高度可容纳约 81% 更多结果；正文模式也统一为 32 px，摘要只在选中结果的底部详情区显示。翻页按实际可见行数计算。

## 本轮交付（2026-12-16）

保留 GPUI、后台查询、请求版本校验、200 条分页和 mmap 服务存储，先完成搜索主流程的第一批改进。

- 主界面、首次引导、设置使用统一颜色；默认跟随系统，支持浅色和深色。系统外观变化会刷新跟随模式。
- 设置页外观选择立即生效并独立保存，不停止或重启 daemon。`fastfind config theme system|light|dark` 也可配置，下次打开 UI 生效；非法值被拒绝。
- 搜索框和模式按钮分两行，结果以图标、文件名、路径和大小分层。文件图标使用现有 SVG 资源，不逐条访问磁盘或启动系统图标提取。
- 简单文件名子串查询高亮命中；结构化条件、通配符和布尔表达式暂不推测高亮范围。
- 单击选中、双击或 Enter 打开；单击后保留输入焦点。打开命令在后台运行，macOS/Linux 的失败退出会反馈原因；Windows 已改用 `ShellExecuteExW`，失败由窗口自己的提示条显示（2026-12-17 落地）。
- 连续输入保留并淡化旧结果，状态显示更新中。旧结果的选择、打开、分页被禁止；鼠标动作携带请求版本，防止延迟点击落到新结果的同一行号。
- 上下键和翻页键导航；翻页跨度按列表可见高度计算。Tab / Shift+Tab 遍历控件，Ctrl+Tab 切换模式；Enter 和其他快捷键在组合态期间交还输入组件，并保护整次按键的回退匹配。
- 两种搜索模式均使用统一行高，缺少摘要不会改变虚拟列表的滚动计算。
- 空查询、无结果、启动中、搜索中和正文未建索引分别说明状态；正文未建索引提供进入设置的按钮。
- 搜索按钮、设置按钮及结果具有可访问名称和角色；焦点遍历与恢复已自动验证，2026-12-18 又在 macOS 真实窗口核对了无障碍树与 `AXPress` 动作（含托盘菜单、语言下拉），实际启动 VoiceOver 听读仍待完成。

## 平台与构建

| 平台 | 本轮变化 | 已验证范围 |
|---|---|---|
| macOS | 两种主题、设置、结果布局、交互、托盘、真实输入法 | 本机编译、60 项 UI 测试；独立测试数据库的原生窗口预览与 2026-12-18 真实窗口验收（键盘/鼠标、拼音候选窗、无障碍树、托盘、全局热键、单实例交接）；安装包/升级/卸载见 [RELEASE-PACKAGING.md](RELEASE-PACKAGING.md) |
| Windows | 托盘（`Shell_NotifyIconW` + 右键菜单）、`ShowWindow` 隐藏/恢复、关闭到托盘、`ShellExecuteExW` 打开及失败提示 | 后端全目标类型检查通过；Desktop UI CI `windows-latest` 编译与无头测试通过；本机无法运行，托盘/热键/打开行为待实机验证 |
| Linux | 按目标启用 X11 和原生 Wayland；X11 窗口状态查询（`x11rb`）；Wayland `GlobalShortcuts` Portal 快捷键；无托盘时窗口入口与关闭退出 | Desktop UI CI `ubuntu-24.04` 编译与无头测试通过；X11 与 Wayland 会话的实机行为待验证 |

Windows 托盘可用时，关闭按钮隐藏窗口，`--hidden` 启动保持不可见；托盘菜单可显示窗口或退出。Linux 没有托盘，启动时总是显示窗口、关闭按钮退出 UI、再次启动走单实例交接唤起已有窗口。Linux Wayland 的全局快捷键走 `org.freedesktop.portal.GlobalShortcuts`：启动时创建会话并绑定（桌面会弹确认框），绑定失败或取消时状态栏提示；快捷键由桌面管理，设置页保存时给出明确提示，不再假装成功。

Wayland 下用门户快捷键唤出时，GPUI 的 `activate()` 只能发不带输入 serial 的 `xdg_activation` token，KWin / Mutter 可能只标记「请求注意」而不抢焦点；要做到必抢焦点需要 GPUI 暴露带 portal `activation_token` 的激活接口。

全局快捷键在 macOS 走 Carbon、Windows 走 `RegisterHotKey`、Linux X11 走 X11；Wayland 已接 `GlobalShortcuts` Portal。窗口激活是否满足各桌面环境的策略需要实机验证。

新增 [Desktop UI CI](../.github/workflows/ui.yml)：在 UI 相关变更时，按仓库固定 nightly 在 macOS、Windows、Ubuntu 上测试、构建 UI 和配套 CLI，并上传二进制。后端 CI 继续使用 stable。截至 `735e53c`，`ubuntu-24.04` 与 `windows-latest` 通过，`macos-latest` 因 runner 排队未完成（本机 macOS 构建与测试另行通过）。构建产物不等同于可分发安装包或原生交互验收。

## 验证与复现

```sh
cargo test -p fastfind-ui --bin fastfind-ui --offline
# 60 passed：包含原有测试、指针单击/双击、旧请求点击保护、
# IME 组合态导航、主题持久化、正文列表高度、字节范围高亮和 XDG 快捷键 trigger。

cargo +stable test --workspace --exclude fastfind-ui --all-targets --offline
# 本机 345 passed

cargo +stable check --workspace --target x86_64-pc-windows-msvc \
  --exclude fastfind-ui --all-targets --offline

./scripts/bundle.sh --no-zip
# target/FastFind.app：本地构建，不替换 /Applications 中的安装版本。

./scripts/verify-macos-bundle.sh
# 用 target/FastFind-0.1.0.zip 在一次性 HOME/Applications 中验证
# 安装、首次索引、升级保留配置与索引、卸载。
```

自动测试里的输入法测试使用文本输入协议模拟组合态；2026-12-18 的 macOS 真实窗口验收另外用系统拼音输入法验证了真实候选窗、方向键、Enter、Escape 与提交（记录见 [UI-PRODUCT-VALIDATION.md](UI-PRODUCT-VALIDATION.md)）。原生预览使用 `/tmp` 中的独立索引，没有重建用户真实索引或替换已安装应用。

## 后续顺序与验收

| 优先级 | 工作 | 验收 |
|---|---|---|
| P1 | 观察三平台 UI CI，修复原生编译、链接及依赖问题 | ubuntu/windows 已通过；macos-latest 待 runner 完成一轮实际日志 |
| P1 | Windows 托盘、窗口恢复、系统文件打开；Linux 窗口激活和 Portal 快捷键 | **代码已落地**（CI 编译通过）；唤出、隐藏、关闭、快捷键冲突、登录启动和单实例交接待实机走通 |
| P1 | 真实输入法与屏幕阅读器验收 | macOS 拼音候选窗、方向键、Enter、Escape、提交与无障碍树已在本机通过；日文输入法、VoiceOver 实际听读待补 |
| 已测 | 界面耗时和内存基线 | 阶段计时、受控 footprint 对比和 1,000 次连续查询已采集，见验收文档 |
| 已实现 | 可视筛选、任务进度、停止及重试 | 文件名计数与正文进度真实；停止回收进程，恢复已保存索引 |
| P2 | 缩放、多屏、长路径、系统字体、屏幕阅读器 | macOS 长文本/多语言/emoji 已验收；Windows 100/125/150/200%、macOS Retina、Linux X11/Wayland 与双屏待实机 |
| P2 | 原生安装、升级、卸载与签名 | macOS bundle 的全新安装、首次索引、升级保留、卸载已验证并脚本化（ad-hoc 签名，未公证）；Windows/Linux 安装包待补 |

性能目标及采样口径、受控内存对比、持续查询结果与真实硬件待验收项已更新到 [UI-PRODUCT-VALIDATION.md](UI-PRODUCT-VALIDATION.md)。软件绘制计时不等于显示器扫描输出。
