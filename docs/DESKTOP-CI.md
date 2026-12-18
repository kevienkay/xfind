# Windows / Linux 桌面 CI 验收

只使用 Mac 开发时，Windows/Linux 由 GitHub 的原生 runner 编译、运行单测和便携包验收。
工作流为 [Desktop UI](../.github/workflows/ui.yml)，脚本变更同样触发；macOS 原有构建继续保留。

## 自动检查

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

步骤摘要展示通过的检查与未覆盖范围。包尚未签名，也没有安装器。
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
