# 三平台桌面 CI 验收

工作流 [Desktop UI](../.github/workflows/ui.yml) 在推送到 `main`、涉及桌面构建或打包的 PR，以及手动运行时触发。三个平台各自在 GitHub 托管 runner 编译桌面程序和 CLI，再打包及验收。后端工作流 [CI](../.github/workflows/ci.yml) 负责引擎测试。

## 下载安装包

打开 [Desktop UI 运行列表](https://github.com/kevienkay/xfind/actions/workflows/ui.yml)，选中提交，在运行摘要中点击下载链接或找到 **Artifacts**。需要手动构建时选择 **Run workflow** 和对应分支。

| Artifact | 解压后内容 | 安装位置 |
|---|---|---|
| `installer-macos-arm64` | `FastFind-<版本>-macos-arm64.dmg` 与 `SHA256SUMS` | Apple Silicon Mac 的 `/Applications/FastFind.app` |
| `installer-windows-x64` | `FastFind-<版本>-windows-x64-setup.exe` 与 `SHA256SUMS` | 默认 `%LOCALAPPDATA%\Programs\FastFind`，当前用户开始菜单 |
| `installer-linux-amd64` | `fastfind_<版本>_amd64.deb` 与 `SHA256SUMS` | Ubuntu 24.04 amd64 的 `/usr/bin` 和 `/usr/share/applications/fastfind.desktop` |

包内均包括同目录的 CLI 和 UI。版本取自 Release CLI 的 `--version`。安装器不自动开启登录启动。macOS 应用采用 ad-hoc 签名，尚未公证。Windows 和 Linux 包未签名。

- macOS 在解压目录执行 `shasum -a 256 -c SHA256SUMS`。打开 DMG，将 FastFind 拖入「应用程序」。卸载时将该应用拖入废纸篓。
- Windows 可用 PowerShell 的 `Get-FileHash .\FastFind-*-windows-x64-setup.exe -Algorithm SHA256` 与摘要或 `SHA256SUMS` 核对，运行安装程序，然后从开始菜单启动。卸载入口在系统的「已安装的应用」。
- Ubuntu 在解压目录执行 `sha256sum -c SHA256SUMS`，通过后执行 `sudo apt install ./fastfind_*_amd64.deb`。通过应用菜单或 `fastfind-ui` 启动，用 `sudo apt remove fastfind` 卸载。其他 Linux 发行版暂未验收。
- 卸载前如已开启登录启动，先从安装目录执行 `fastfind login off`，退出窗口和常驻服务。卸载保留用户配置与索引。

## 安装器自动验收

[打包脚本](../scripts/installers/build.py) 使用 macOS 的 `hdiutil`、Windows 的 Inno Setup 6 和 Ubuntu 的 `dpkg-deb`。Linux 通过 `dpkg-shlibdeps` 计算动态链接依赖，另列出桌面运行所用的外部工具和动态加载库。构建两份 Release 二进制后可在对应平台用 Python 3.9+ 执行 `scripts/installers/build.py`，默认在 `target/installers/` 生成文件。

GitHub 托管 runner 添加 `--ci-test`。macOS 挂载 DMG，将 app 复制到临时 Applications 目录，验证签名、架构和入口。Windows 静默安装 EXE，Ubuntu 用 `dpkg` 安装 DEB，再检查各自的菜单入口。三平台均比对二进制哈希、执行版本及帮助命令、在临时数据库建索引并搜索。卸载后检查应用文件已移除、数据库快照保留。

安装验收通过后立即上传对应安装包。文档搜索和便携包检查独立执行，若后续检查失败，运行仍会标记失败。安装器检查尚未覆盖跨版本升级、真实菜单点击和登录启动。

## 便携包自动检查

共享逻辑在 `scripts/verify-desktop.py`，只依赖 Python 3.9+ 标准库。
Windows PowerShell 和 Linux Shell 入口调用同一套检查，避免两种实现产生不同验收标准。

1. 将 CLI、UI、验收脚本和 `manifest.json` 打成 ZIP，记录版本、提交、平台与 SHA-256。
2. 解压到带空格的安装目录，逐文件验证哈希，执行 CLI 版本和 UI `--help`。
3. 在私有 HOME/数据库内建立夹具索引，验证文件名、正文、结构化过滤与中文/空格/重音文件名。
4. 启动包内 daemon，检查搜索 JSON 的 `load_us = null`，防止静默退回离线加载也被算作通过。
5. 运行中新建文件，等待其通过 daemon 被检索到。
6. 停止进程后记录配置与快照哈希，重新解压替换程序，验证哈希不变、设置与正文索引仍可使用。
7. 回收本次启动的进程并删除私有安装/数据目录，保留诊断日志和验收报告。

这是**同版本便携目录替换与删除**测试，不代表跨版本升级或系统安装器/卸载器验证。
脚本不调用 `login on/off`，不修改真实用户的注册表登录项、launchd 或 autostart。

## Linux 原生窗口冒烟

Ubuntu runner 用 `dbus-run-session`、Xvfb、Openbox 和 Mesa Lavapipe 运行真正的 GPUI 窗口。
`--ui-smoke` 驱动现有开发探针，等待十类用例全部产生绘制后采样，并断言文件名、正文用例都返回夹具结果。
随后启动第二个实例交接中文查询，必须由原实例绘制出唯一匹配结果。
未启动窗口、只启动 daemon 或仅返回搜索结果，均不足以让该步骤通过。

该环境没有真实 GPU，不以冒烟采样的耗时判断性能；它覆盖 X11，**不覆盖 Wayland Portal、输入法候选窗、
托盘点击、多屏和真实焦点策略**。窗口连接的是脚本持有的私有 daemon，UI 自动拉起 daemon 的桌面验收仍需另测。

## 产物与诊断

GitHub Actions 运行页的 Artifacts：

- `desktop-windows-latest` / `desktop-ubuntu-24.04`：原有两个裸二进制。
- `acceptance-windows-latest` / `acceptance-ubuntu-24.04`：便携 ZIP、`SHA256SUMS`、`report.json`、`report.md`、命令和进程日志。
- Linux 另附 `vulkan.txt` 与窗口管理器日志。步骤失败时也上传已有诊断；未生成的产物不会被当作成功。

步骤摘要展示通过的检查与未覆盖范围。便携版保留为独立下载项。
macOS runner 的排队/取消独立于 Windows/Linux 检查，本机 macOS 验收见 [RELEASE-PACKAGING.md](RELEASE-PACKAGING.md)。

## 后续远程 Windows 复用

下载验收产物中的 ZIP 并解压，在其目录运行（需要 Python）：

```powershell
python scripts/verify-desktop.py --bin-dir . --out ../fastfind-check
# 已登录且可见的 Windows 桌面上可追加窗口启动/绘制/交接冒烟：
python scripts/verify-desktop.py --bin-dir . --out ../fastfind-ui-check --ui-smoke
```

`--out` 必须是新目录。测试不会注册登录项，但 GUI 冒烟会激活测试窗口，使用 `Ctrl+Alt+Shift+F12`，
因此应在独立测试会话运行。即使该脚本通过，仍需人工验证托盘、热键、关闭/恢复、中文输入、文件打开、
权限失败、登录启动与安装卸载；远程连接软件也可能截获快捷键，需要分别记录。

Linux 本机图形会话的入口为：

```sh
./scripts/verify-linux-desktop.sh --bin-dir target/release --out /tmp/fastfind-check --ui-smoke
```
