# 预发布包与安装验证

Desktop UI 工作流构建并验收三平台预发布包，macOS 提供 DMG，Windows 提供 EXE，Ubuntu 提供 DEB。macOS 还可在本机生成应用 ZIP 并验证桌面启动和同版本替换。自动验收范围和产物见 [DESKTOP-CI.md](DESKTOP-CI.md)。

## 现状

| 平台 | 产物 | 构建方式 | 验收范围 |
|---|---|---|---|
| macOS | arm64 DMG、SHA-256、本地应用 ZIP | Desktop UI CI `macos-15`（ARM64）用 `hdiutil` 生成镜像，包内应用采用 ad-hoc 签名 | DMG 挂载、临时安装、CLI 搜索和卸载。本地 ZIP 另验收桌面启动和同版本替换 |
| Windows | x64 安装 EXE、便携 ZIP、二进制、SHA-256、验收报告 | Desktop UI CI `windows-latest` | Inno Setup 安装、开始菜单入口、搜索、卸载及便携包测试，交互待实机 |
| Linux | amd64 DEB、便携 ZIP、二进制、SHA-256、验收报告 | Desktop UI CI `ubuntu-24.04` | dpkg 安装、桌面入口、搜索、卸载，另在虚拟 X11 桌面验收便携版，Wayland 待实机 |

签名现状：macOS 只有 ad-hoc 签名（`codesign --sign -`），够本机运行，Gatekeeper 会报告“未识别开发者”；没有 Developer ID、公证和 notarization。Windows/Linux 安装包和便携版均未签名。macOS 产物是 `arm64` 单架构，不含 Intel；`Info.plist` 最低系统版本 11.0。

## macOS 包

```sh
./scripts/bundle.sh                 # → target/WingFind.app 和 target/WingFind-0.1.0.zip
./scripts/verify-macos-bundle.sh    # 在一次性 HOME/Applications 中验证 zip，不碰真实安装
```

`WingFind.app/Contents/MacOS/` 里有两个二进制：`fastfind-ui`（窗口、热键、菜单栏和程序坞入口）和 `fastfind`（CLI）。UI 通过“与自己同级的 `fastfind`”启动守护进程、运行首次索引和 `login`，所以两者必须待在同一个 bundle 里；`Info.plist` 的 `CFBundleIdentifier` 是 `dev.fastfind.app`，`CFBundleShortVersionString` 取自 `Cargo.toml`。`LSUIElement = false`，程序坞与菜单栏使用同一套 WingFind 图标。将应用安装到「应用程序」后，可右键程序坞图标，选择「选项 → 在程序坞中保留」。关闭窗口后点击程序坞图标可恢复窗口。

用户数据都在 `~/.fastfind`（配置 `config`、各卷索引 `<slug>/native-index/`、`log/`、`service.log`），不在 app bundle 内。登录项是 `~/Library/LaunchAgents/dev.fastfind.agent.plist`，指向 bundle 内的 `fastfind-ui`。

### 可重复验证脚本

`scripts/verify-macos-bundle.sh [zip]` 用 `mktemp -d` 建一个临时 HOME 和临时 Applications 目录，**不写真实 HOME、`~/.fastfind`、`/Applications` 或 launchd**，退出时清理自己启动的 UI 和守护进程。四步：

1. **package**：`ditto -x -k` 解压 zip，检查两个二进制、`plutil -lint`、`CFBundleShortVersionString` 等于 `Cargo.toml` 版本、`CFBundleExecutable = fastfind-ui`、`LSUIElement = false`、`codesign --verify --deep --strict` 通过。使用 Python 3 对解压后的 CLI 运行 `verify-documents.py --quality`，确保包里包含可用的文档解析与变化跟踪功能。
2. **fresh install / first index / UI launch**：把 app 复制到临时 Applications；用 bundle 内 CLI 对临时 HOME 里的三个夹具文件建索引并搜索到 `report-alpha.txt`；启动 bundle 内 UI（带 `--db` 和空闲的 `--hotkey ctrl+alt+shift+f12`，避免与已安装实例的 `cmd+shift+space` 冲突），等待 UI 从 `Contents/MacOS` 拉起守护进程并让 `fastfind search report --json` 经由守护进程返回结果，然后结束 UI 和守护进程。
3. **upgrade**：通过 bundle 内 CLI 写入 `theme = dark`、`language = en`、`exclude …/Documents/ignored`；记录 `config` 与 `snapshot.bin` 的 SHA-256；删除已安装 app，重新从 zip 解压复制（模拟替换 app），再次比对两个哈希不变、配置仍在，重新启动 UI 后同一索引仍能搜索。
4. **uninstall**：确认临时 HOME 没有登录项（`login status` 报告未安装、plist 不存在）；删除 app 与 `~/.fastfind` 后确认两者都不存在。

脚本需要解锁的图形会话（要真正启动 UI）。它**不**执行 `login on`：登录项的 launchd label `dev.fastfind.agent` 与已安装实例共享，在临时 HOME 里 bootstrap 会先 `bootout` 真实用户可能正在运行的登录项。登录项文件本身的写入/删除由 `login` 模块测试和 `fastfind login on|off` 覆盖；卸载步骤检查的是“不留下登录项”。

### 2026-12-26 本地候选包

基于 `515366e` 和本地分页确认修复构建的 arm64 包 `FastFind-0.1.0.zip` 共 12,590,678 字节，SHA-256 为 `bdba47bdae2d245e6b514b48a40b04e9f1ff83f900006d6fddef9a1b41dcc42a`。采用 ad-hoc 签名，未公证。

- 四步验证全部通过。解压后的 CLI 通过离线与 daemon 混合搜索、文档预览、保存查询及清理检查。120 份合成文档的 12 条查询均首位命中且位置正确，1,001 个匹配文件分两页逐一确认，无遗漏或重复。
- 另在临时数据库中用 12 月 18 日旧包 CLI 建立文件名与文本索引，切到新包添加 DOCX 目录和保存查询，回退旧 CLI 再切回新 CLI。各步均能搜索原文件名和文本、读取主题设置，快照字节不变。回到新 CLI 后，规则和 DOCX 命中仍在。两个构建均为 `0.1.0`，跨版本升级仍待验证。

### 本机实跑记录（2026-12-18）

环境：macOS 26.6.2（25G83）、Apple M4、单屏 Redmi 27 NQ 2560×1440、未锁定图形会话。

```text
$ ./scripts/bundle.sh
building 0.1.0
   Compiling fastfind v0.1.0 (/Users/ycy/Documents/project/xfind/apps/cli)
    Finished `release` profile [optimized] target(s) in 11.50s
assembling /Users/ycy/Documents/project/xfind/target/FastFind.app
signing
  /Users/ycy/Documents/project/xfind/target/FastFind.app: replacing existing signature
zipping /Users/ycy/Documents/project/xfind/target/FastFind-0.1.0.zip

$ codesign --verify --deep --strict --verbose=2 target/FastFind.app
--validated:.../Contents/MacOS/fastfind
target/FastFind.app: valid on disk
target/FastFind.app: satisfies its Designated Requirement

$ ./scripts/verify-macos-bundle.sh
== 1. package ==
ok   zip extracts, plist matches 0.1.0, ad-hoc signature verifies
== 2. fresh install, first index, UI launch ==
ok   bundled CLI built the first index and finds report-alpha.txt
ok   bundled UI started the daemon from Contents/MacOS and search answers through it
== 3. upgrade keeps config and index ==
ok   fresh extraction kept config and snapshot hashes; search works with saved settings
== 4. uninstall ==
ok   removing the app and ~/.fastfind leaves no app files or login item

all checks passed for /Users/ycy/Documents/project/xfind/target/FastFind-0.1.0.zip (FastFind 0.1.0)
```

产物：`FastFind.app` 约 24 MB（`fastfind-ui` 19,173,456 B、`fastfind` 6,183,312 B），zip 9,398,012 B，两个二进制均为 `arm64`。`Info.plist` 检查通过（版本 0.1.0、`LSUIElement = true`、`CFBundleExecutable = fastfind-ui`）。

同一天还做了两项**通过真实界面**的补充验证（记录见 [UI-PRODUCT-VALIDATION.md](UI-PRODUCT-VALIDATION.md) 的「真实环境验收记录」）：

- **首次索引走真实 UI**：隔离 HOME/数据库启动 UI，无障碍树里出现首次启动面板（`My files`、`The whole disk`、`Also search inside files` 复选框、`Build the index` 按钮、状态 `Nothing indexed yet.`）；对 `Build the index` 执行无障碍 `AXPress` 后，bundle 外构建的同版本二进制在隔离数据库里生成了索引与守护进程，面板消失，焦点落在搜索框，搜索 `report` 返回夹具文件。
- **配置跨重启保留**：在设置页用真实鼠标点击 `Dark`，窗口立即切到深色，`~/.fastfind/config` 写入 `theme = "dark"`；结束进程重新启动后仍是深色主题。

### 升级说明

同一版本替换 app 已验证（第 3 步）。跨版本升级没有在本机模拟：仓库当前只有一个版本号 `0.1.0`，需要先有第二个版本的构建才能做真实的旧→新升级测试。可以确定的是 app 替换不触碰 `~/.fastfind`（哈希验证），索引与配置都在用户目录；旧索引能否被新版本打开取决于快照格式兼容性，这需要下一个版本发布时补测。

### 卸载

推荐顺序：

```sh
/Applications/WingFind.app/Contents/MacOS/fastfind login off   # 先删登录项，否则 plist 会指向不存在的 app
# 退出菜单栏里的 WingFind（托盘菜单 Quit，或退出进程）
rm -rf /Applications/WingFind.app
rm -rf ~/.fastfind                                              # 索引、配置、日志
```

- `login off` 删除 `~/Library/LaunchAgents/dev.fastfind.agent.plist` 并 `launchctl bootout` 该 job；没有安装时输出 `off · there was nothing to remove` 并返回 0（隔离 HOME 实测）。
- 只把 app 拖进废纸篓而跳过前两步，会留下登录项 plist（下次登录 launchd 找不到程序）和 `~/.fastfind`（索引、配置、`log/agent.log`、`service.log`）。
- 正在运行的守护进程会在退出 UI 后继续驻留（设计如此）；卸载前应退出 UI 并结束 `fastfind serve` 进程，或注销后删除。

## Windows / Linux（待实机）

在 GitHub Actions 的 Desktop UI 运行页，安装包对应 `installer-windows-x64` 和 `installer-linux-amd64`。便携包与报告使用 `acceptance-*`，裸二进制使用 `desktop-*`。各平台的实际验收结果以对应提交的运行记录为准。以下清单用于补充实机验证。

| 步骤 | 操作 | 通过条件 |
|---|---|---|
| 全新安装 | 运行 Windows 安装程序或使用 `sudo apt install ./wingfind_*_amd64.deb`，从菜单启动 | 能启动 `fastfind-ui`，同目录 `fastfind` 被找到 |
| 首次索引 | 首次启动面板选 `My files` 或 `The whole disk`，点 `Build the index` | 生成 `~/.fastfind` 下的索引并启动守护进程，搜索可用 |
| 升级保留 | 运行新版安装程序或安装新版 DEB，启动 UI 和搜索 | `config`（主题、语言、排除目录）与索引保留，旧索引可搜索 |
| 卸载 | `fastfind login off`（Windows 删除 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的 `fastFind` 值，Linux 删除 `~/.config/autostart/fastfind.desktop`），退出 UI/守护进程，在系统设置卸载或执行 `sudo apt remove fastfind` | 无残留进程、登录项、程序或菜单入口，用户索引和配置保留 |

Windows 托盘/热键/隐藏恢复、Linux X11/Wayland 与 Portal 快捷键的实机清单见 [ROADMAP.md](ROADMAP.md) 的两节 P1；这些与安装包验证应在同一批实机轮次完成。
