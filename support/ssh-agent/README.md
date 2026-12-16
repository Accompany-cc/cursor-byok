# Cursor BYOK 1.0.5 · Windows 自动 SSH 代理

已配置的电脑只需打开 Cursor BYOK。右键托盘图标可查看状态，无需点击启动、输入地址或保留终端窗口。待 **Agents SSH · 已就绪** 后，在 Cursor 的 Agents 窗口连接同一个 Ubuntu 用户。IDE 和本地项目仍使用原来的本地代理。

## 工作方式

- 前提是 BYOK 已启用 Cursor 接管，Windows OpenSSH 能在不输入密码的情况下登录已验证的目标，Ubuntu 有 Python 3.11+ 并允许反向 Unix 套接字转发。按 Cursor 3.34.23 的 Molten 部署清单适配。首次需要 Cursor 已在远端部署过对应的 Agent Host，HTTP 兼容模式为 HTTP/1.1。
- 启动时读取当前 Windows 用户的 `%USERPROFILE%\.cursor-byok-v3\agents-ssh.json`，只连接明确配置的一台受信任主机。未配置时不主动连接任何历史主机。迁移电脑或变更主机时才需要编辑此文件并重新打开 BYOK。示例为 `{"destination":"user@my-host"}`，也可用 SSH 别名，非默认端口可加 `"port":2222`。
- BYOK 接管就绪后，桌面端通过系统 OpenSSH 建立反向隧道。远端只在回环地址开启临时认证代理，通过私有 Unix 套接字连接到实际的 Windows BYOK 端口。仅远端 Agent Host 及继承其环境的进程使用代理和公开 CA。不会复制 CA 私钥或修改系统代理。
- 隧道只允许 Cursor 域名的 HTTPS CONNECT。继承此代理的工具访问其他网站可能收到 403。请只为可信主机配置自动连接。
- 关闭主窗口仍会留在托盘运行。关闭接管或退出 BYOK 会结束其管理的 SSH 会话，请先完成远程任务。SSH 断线后自动重试，最长间隔 60 秒，正在运行的任务可能中断。

## 托盘状态

| 状态 | 说明 |
|---|---|
| 未配置 / 配置无效 | 未设置自动连接目标或配置不符合格式。本地和 IDE 仍可使用。 |
| 等待本地代理 | 等待 BYOK 接管开启且 CA 就绪。 |
| 正在连接 | 正在建立隧道，检查 TLS、BYOK 后端及远程 Node 运行时。 |
| 等待原有远程会话退出 | 已有守护进程占用。先保存任务、关闭连接该主机的旧 Cursor 窗口或旧版代理，BYOK 将在它退出后自动继续。不会强杀非本应用启动的进程。 |
| 已就绪 | 已启动带代理的远程 Agent Host，可以连接 Cursor。 |
| 断开，自动重试中 | 检查 SSH 连接、BYOK 接管和远端部署版本。 |

## 升级和验收

从 1.0.4 升级时，保存工作并退出 Cursor，停止以前单独打开的代理窗口，退出旧 BYOK 后安装。安装程序不会主动接管其他 SSH 目标。Windows 安装包内已嵌入远程助手，无需下载脚本。

在 Ubuntu 仓库中可执行 `cd support/ssh-agent && python3 -B -m unittest -v`。Windows 上分别验证 IDE/Agents 的本地和 SSH 会话，包括流式回复、工具调用、多轮对话和取消。用 Cursor 日志中的请求标识与 BYOK 的 `llm_calls.run_id` 或 `runs.cursor_request_id` 对照确认实际模型调用。
