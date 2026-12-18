# yhShell-Rust

参考 yhShell 全功能重构的 Windows 桌面 SSH 客户端。后端使用 Rust；界面保留原项目的 HTML/CSS/JavaScript 和 xterm.js，通过 Wry/WebView2 原生 IPC 连接 Rust，不需要 Python、不启动本地 HTTP 服务。

## 运行环境

- Windows 10/11 x64，已安装 Microsoft Edge WebView2 Evergreen Runtime。
- 开发构建：Rust stable；MSVC 工具链需要 Visual Studio C++ Build Tools / Windows SDK；GNU 工具链需要 MinGW-w64 GCC/binutils。
- 当前开发环境的工具安装在项目 `.tools/` 内，不修改系统 PATH。`build.ps1` 会自动使用这些本地工具；此目录不属于发行内容。

```powershell
# Debug 构建
powershell -ExecutionPolicy Bypass -File .\build.ps1
# 单元测试并构建
powershell -ExecutionPolicy Bypass -File .\build.ps1 -Test
# Release 构建
.\build.ps1 -Release
# 便携 ZIP + NSIS 安装包 + SHA256（需要 NSIS 3）
.\build.ps1 -Package
# 启动
.\target\debug\yhshell-rust.exe
```

图标、界面和前端依赖均嵌入 EXE，无需另带 web 目录。GNU 构建需同时保留打包脚本自动复制的 `WebView2Loader.dll`（微软官方加载器）。首次下载 Rust crates 和编译原生 SSH 库可能需要较长时间。

安装包通过 UAC 请求管理员权限，默认安装到 `%ProgramFiles%\yhShell-Rust`。安装向导始终显示目录选择，并在重装或升级时预填上一次机器级安装的目录。旧版按用户安装不会自动迁移；如不再需要，可自行卸载。安装完成后请从开始菜单正常启动，便携版则可直接解压运行，无需管理员权限。

打包时请先关闭暂存目录中的便携版（构建脚本会尝试关闭本次 `dist` 暂存目录内正在运行的 `yhShell-Rust.exe`，不会停止已安装的副本）。遇到短暂的文件占用时会有限重试；ZIP 和安装包先写临时文件，生成成功后再替换各自的旧文件。

## 功能范围

- SSH PTY 交互终端：密码、私钥及口令、SSH Agent、keyboard-interactive/MFA，主机管理、重连、多标签与递归左右/上下分屏。
- 共用交互式 SSH 终端的 AI Agent：OpenAI 兼容 SSE 流式输出、工具调用、多步执行；可停止回复，也可直接发送新消息打断当前回复。同一终端的各个 AI 对话标签独立。
- 三种执行策略：逐条确认、仅通过本地只读规则和 AI 复核后自动执行、全部自动。复核只发送待审命令，不带对话历史、用途说明或工具定义；危险命令、复核失败或结论不明确时需要人工确认。
- 多供应商和模型：支持连接测试、手动添加和勾选模型。定期同步和「立即同步」只刷新候选，不改勾选；保存尚无任何候选的可同步供应商后会立即后台拉取候选。编辑窗口内「获取模型」只保留上游仍提供的勾选，保存后生效。
- 对话本地存档、查看、删除、Markdown 导出、同主机继续。
- ZMODEM rz/sz：CRC16/CRC32、多文件、二进制/中文文件名、下载目录、确认、自动改名、进度和取消。
- 原版完整 128 条内置命令、分组/搜索/变量填写、自定义/编辑/隐藏/恢复。
- 深浅主题、字号、终端规则高亮、剪贴板、快捷键、上下文菜单、原生无边框窗口操作。
- GitHub 稳定版检查与独立缓存；不自动下载安装。

## 配置与安全

默认数据目录：`%APPDATA%\yhShell-Rust`，与原 Python 版本隔离，**不会自动读取或覆盖原来的个人配置**。

可用 `YHSHELL_HOME` 指定数据目录，兼容旧环境变量 `YHSELL_HOME`。若需要迁移，先备份，再将原配置和 conversations 复制到新目录；DPAPI 凭据仅同一 Windows 用户/机器可解密。旧扁平模型配置支持迁移。

- SSH 密码、私钥口令、API Key 使用当前用户 Windows DPAPI 加密；普通配置返回不会泄露明文。显式显示秘密操作除外。
- 未知 SSH 主机使用首次信任写入用户 `.ssh/known_hosts`；密钥改变拒绝连接。可通过配置中的 `settings.knownHostsPath` 指定独立文件。
- AI 会将主机信息及执行结果发送给所配置的模型服务；对话存档仍为本机明文 JSON，请留意敏感输出。
- 全部自动执行仍有风险，规则匹配不能代替人工审核。
- 外部页面不允许在原生 WebView 内导航，避免不可信网页访问 IPC。

## 测试接口

```powershell
# 无 GUI 配置/资源自检
.\target\debug\yhshell-rust.exe --self-check
# 行式 JSON 本地测试入口：每行 {"method":"bootstrap","args":[]}
.\target\debug\yhshell-rust.exe --stdio-api
# 原界面 Mock 回归（需安装 puppeteer-core 与 Edge）
node tests\ui_mock.mjs
```

`--stdio-api` 仅在进程标准输入输出上工作，不监听网络，主要用于真实 Rust 后端集成测试。测试时应设置临时 `YHSHELL_HOME`，不要使用个人配置目录。

已经完成：32 项 Rust 单元测试、完整前端回归、ZMODEM 独立双向互通、原生 WebView2 实机启动/IPC/最大化恢复，以及真实本地 SSH + SSE AI 工具循环集成。详细范围见 `VALIDATION.md`。

开发用集成测试（Python 仅用于假服务与测试驱动，不属于应用运行依赖）：

```powershell
# 需 paramiko 与 BusyBox for Windows
python tests/integration.py --binary target/debug/yhshell-rust.exe --busybox C:/Tools/busybox64.exe
# 原生 WebView2 浏览器自动化；会打开并关闭测试窗口
node tests/native_gui.mjs
# 独立 ZMODEM peer 互通
node tests/zmodem_interop.mjs target/debug/zmodem-peer.exe
```

## 架构

| 模块 | 职责 |
|---|---|
| `src/main.rs` | 原生窗口、嵌入资源、IPC 分发、命令行测试入口 |
| `src/backend.rs` | 原前端 API 契约、后台模型同步、文件选择与目录操作 |
| `src/store.rs` | 配置迁移、DPAPI、主机/供应商/命令管理 |
| `src/ssh.rs` | 每终端独立 SSH 线程、PTY、MFA、同终端命令捕获 |
| `src/zmodem.rs` / `src/transfer.rs` | 协议编解码、文件传输和进度状态 |
| `src/agent.rs` | SSE、工具调用循环、执行策略和对话状态 |
| `src/history.rs` | 原子存档、恢复、列表与 Markdown |
| `src/updater.rs` | 匿名 GitHub 更新检查、缓存与限流退避 |
| `web/` | 保留原界面与 xterm.js；rust-bridge 适配原调用方式 |

## 与原版的差异和限制

- 复制会话/分屏复用原已认证的 SSH transport 并按引用计数管理连接生命周期；关闭源会话不会中断副本，原连接失效时需要重新连接并完成认证。
- Rust 发行版本与原 Python 项目独立；现更新检查仍参考原官方仓库，仅提示版本，不代表对应 Rust 二进制已发布。
- Agent 仍要求远端 POSIX shell 和常见提示符；交互式密码/fullscreen 程序不适合工具执行。
- ZMODEM 不支持目录递归和断点续传。
- 构建、测试与功能验证结果另见 `VALIDATION.md`；未验证的场景不会视为已通过。

原界面、图标和命令数据来自参考项目；发布前请确认原项目及 xterm.js 等第三方资源的授权要求。
