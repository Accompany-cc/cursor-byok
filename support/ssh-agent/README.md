# Agents SSH 代理（Windows → Ubuntu，实验性）

使用 Windows 上正在运行的 Cursor BYOK，不需要重新打包桌面端。仅适用于从 Windows 连接远端 Linux 的 Molten Agents 窗口。日常使用 IDE 或本地工作区无需开启此工具。

## 使用方法

在 Windows 1.0.4 中，先启用 BYOK 接管，右键托盘图标选择“启动 Agents SSH 代理…”。在 PowerShell 的 `Destination` 提示处输入 SSH 别名或 `user@host`。等待就绪后再连接 Cursor，使用时保留该窗口。请先结束旧的远程会话，详见下方。

命令行检查或手动启动时，进入安装目录下的 `ssh-agent` 子目录，或把本目录复制到 Windows，保留 `Start-ByokSsh.ps1` 和 `agent.py` 在同一目录。在该目录打开 PowerShell，确认 BYOK 已启用代理接管，OpenSSH 已验证目标主机且可以免交互登录。

```powershell
# 第一步，只检查。把示例目标替换为 SSH 别名或 user@host，非默认端口可加 -Port 2222
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\Start-ByokSsh.ps1 user@my-host

# 第二步，仅在 Existing Agent Host: False 时启动
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\Start-ByokSsh.ps1 user@my-host -Start
```

- 检查会验证反向转发、公开 CA、BYOK 健康接口和 Cursor 自带 Node 的代理访问。两条 HTTP 204 只代表网络和后端可达。
- 如果显示 `Existing Agent Host: True`，先保存工作并关闭该主机的所有 Cursor 远程窗口，等旧进程退出后再检查。若守护进程常驻，可以在下一次 Ubuntu 正常重启后、重新连接 Cursor 前启动工具。不要强杀有任务的守护进程。
- 看到 `Agent Host ready` 后再打开 Cursor Agents，连接同一台主机、同一用户。保持 PowerShell 窗口打开。
- 关闭时先结束任务并断开 Cursor 远程窗口，再在 PowerShell 按 Ctrl+C。工具只管理自己启动的进程。断线可能中止该进程中的任务。端口变化、证书更新或断线后重新执行检查和启动。
- 恢复默认行为时关闭工具，再让 Cursor 自行连接。工具不写全局代理、Shell 启动文件或系统证书库。专用日志在 `~/.grok/agent-host-daemon/byok-daemon.log`，可能含会话信息，请勿直接分享。

## 原理与限制

```text
Ubuntu Agent Host（进程级 HTTPS_PROXY 和 NODE_EXTRA_CA_CERTS）
  → 127.0.0.1 随机端口，临时认证，仅允许 Cursor 域名的 HTTPS CONNECT
  → 当前用户私有 Unix 套接字，OpenSSH -R
  → Windows Cursor BYOK 的实际代理端口
  → BYOK 后端和插件
```

- 前置条件为 Ubuntu、Python 3.11+、允许反向 Unix 套接字转发的 SSH 服务。Cursor 至少已连接此主机一次并部署 Molten。按 3.34.23 实机清单适配，校验 3.34.x、HTTP/1.1、运行时与部署参数。部署布局或标志不符时停止，不改原程序。
- 仅把公开 `ca.crt` 和脚本发送到可信 SSH 主机。该主机可通过隧道使用 Windows BYOK 的能力。仅在你信任的主机上启用。桥接仅允许 `*.cursor.sh` 和 `*.cursor.com` 的 443 端口。继承代理变量的其他工具如果访问非 Cursor 站点，可能收到 403。
- 默认不介入已经运行的实例。多个窗口可能复用同一守护进程。若 Cursor 替换了守护进程，需重新验证代理。当前版本不自动重连，不提供常驻服务。
- 该工具使用已安装的 Agent Host 和启动清单。Cursor 升级后需重新验证。代理只负责网络转发，不变更账户权限。

## 回归验证

在 Ubuntu 项目根目录运行 `cd support/ssh-agent && python3 -B -m unittest -v`。

Windows 上分别验证 IDE/Agents × 本地/SSH 四种组合。用普通 API 模型和插件模型分别新建会话，检查流式回答、第二轮上下文、一次只读工具调用和取消。重点复测 `gpt-6.2-sol` 与 `gpt-6.3-astra`。不要只依据隧道计数判断成功。

在 `%APPDATA%\Cursor\molten\logs\molten.log` 找到本轮 `request_id`，与远端日志的 `generationUUID` 对照。在本机用只读 SQLite 打开 `%USERPROFILE%\.cursor-byok-v3\cursor-byok.db`，绑定请求 ID 核实实际调用。不同推理路径的记录可能不同。

```sql
SELECT r.cursor_request_id, r.status, c.model_id, c.provider_type,
       c.status AS call_status, c.http_status
FROM runs r LEFT JOIN llm_calls c ON c.run_id = r.run_id
WHERE r.cursor_request_id = ?;
```

验收要求新会话能收到有效回复、工具结果可回传、BYOK 能对应到实际模型调用，且原有 IDE 工作方式无回归。
