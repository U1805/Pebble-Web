# Pebble Web 对齐说明

文档导航：[Web 模块说明](README.md) · [开发与维护指南](DEVELOPMENT.md)。

本文维护 Tauri/Web 的当前平台差异、上游兼容补丁和已确认缺口。业务语义以当前 Tauri 实现为准，Web 通过平台适配保持参数、结果、持久化、远端写回、恢复和事件等价。

## 上游兼容补丁

补丁集中在 `src-web/patch/`，通过小范围接入处理经验证的上游问题。命名、准入和移除规则见[开发指南](DEVELOPMENT.md#上游兼容补丁与差异台账)。

| 补丁 | 适用问题 | Web 行为 |
| --- | --- | --- |
| `drafts.rs` | 缺少 Drafts 文件夹时，本地草稿的目录归属为空 | 创建并复用 `__local_drafts__`，保持草稿可见 |
| `outgoing.rs` | 本地外发占位记录缺少会话归属 | 写入前按共享线程规则计算 `thread_id` |
| `archive.rs` | IMAP 使用本地 Archive 回退时，服务器原件可能被再次同步为活动记录 | 单封和批量归档使用服务器 Archive 目标，缺少目标时返回操作错误 |
| `batch_delete.rs` | 批量删除与重放可能错误软删除 Trash 邮件，离线永久删除可能提前清理本地记录 | 普通删除后保持 Trash 可见，服务器确认永久删除后清理本地记录 |
| `folders.rs` | 首次远端同步前过滤本地目录，影响草稿及外发记录可见性 | 保留本地 Drafts/Outbox/Sent |
| `sidebar_empty_accounts.ts` | 经典侧栏在多个空账户之间反复切换 | 空文件夹回退到稳定的聚合邮箱 |
| `thread_read_starred_cache.ts` | 会话已读操作后，星标缓存可能保留旧状态 | 同步刷新星标查询 |
| `notification_open_selection.ts` | 侧栏初始化文件夹时清空通知打开的邮件选择 | 初始化时保留通知选择，用户切换文件夹时按共享规则清理 |
| `gmail_oauth.rs` | Gmail 授权请求缺少离线访问参数 | 请求离线访问和授权确认，并校验 refresh token 可用性 |

### 共享层已知限制

Web 继续复用共享 SMTP/IMAP transport，以下限制随共享实现适用：

- SMTP 回复缺少 `Message-ID` / `References`，回复后未设置 IMAP `\Answered`。
- IMAP IDLE 偶发漏掉首次事件。
- IMAP `UID STORE` 的 tagged `NO` / `BAD` 响应可能被视为成功，已读更新与排队依据共享传输层返回值。
- 已入队操作按同一邮件顺序重放，后续直接在线命令可能先执行。邮件发生排队移动时，等待队列完成后继续修改，使远端文件夹与 UID 保持对应。

## 桌面专属功能

| 能力 | Web 行为 |
| --- | --- |
| 开机启动 | `get_autostart_enabled` 返回不可用；设置命令返回不支持错误，界面保留原设置 |
| 隐藏到托盘及关闭窗口偏好 | 用户修改返回不支持错误；共享启动流程的关闭守卫初始化作为兼容调用接收 |
| 定时发送的原生退出确认 | 查询返回 `false`，确认命令为 NOOP；发送任务由服务端持有 |
| 托盘菜单文案 | 接受同步调用，作为 NOOP 处理 |
| 启动 mailto 队列 | `take_pending_mailto_urls` 返回空队列 |
| 默认邮件客户端设置 | 提示由桌面应用提供 |
| 原生标题栏与窗口控制 | Web CSS 隐藏共享 TitleBar，窗口由浏览器管理，Tauri window shim 提供兼容返回 |
| 托盘注意力标记 | 返回 `attention_active: false` |

对应实现集中在 `frontend/runtime/desktop.ts`、`desktop-preferences.ts` 和 `frontend/tauri/window.ts`。

## 浏览器等价实现

### 命令、事件与启动

Web command 使用鉴权 HTTP，事件使用鉴权 WebSocket。参数和错误约定见[开发指南](DEVELOPMENT.md#command-与-event-契约)。

只要存在 listener 和有效会话，普通 WebSocket 断线会重连；服务端返回 `4001` 表示会话失效，浏览器回到登录流程。

启动页通过公开 HTTP 状态显示初始化和升级进度，邮件业务保持登录保护。启动与健康检查的操作说明见 [README](README.md#从源码运行)。

### 存储与密钥

桌面 profile 使用本机应用数据目录；Web shim 使用固定的 `web` namespace，为当前浏览器的界面偏好提供稳定作用域。服务端同名 command 保持鉴权。

桌面数据密钥由操作系统 credential store 管理；Web 从 `PEBBLE_ENCRYPTION_KEY` 或数据目录的 `encryption.key` 读取，首次缺少密钥时生成并持久化。加密格式沿用共享实现。

### 后台同步与发送

Web 持久化 realtime preference，服务重启后恢复同步模式；`manual` 由用户触发同步。浏览器关闭后，服务继续承担同步、待发送任务和提醒。

撤销及定时发送按服务端 UTC 期限执行。重启后，未来任务继续等待，过期或结果待确认的任务按共享规则进入待复核状态，用户在定时发送列表处理。

### 文件与本地邮件存档

浏览器通过 multipart 上传，服务端在受控目录准备附件和导入文件。下载使用鉴权 HTTP 与 Blob，浏览器决定最终保存位置。

保存全部附件和多个 EML 导出使用 ZIP，shim 返回各项结果。临时下载凭证短期有效，服务重启后重新发起下载。本地邮件存档位于服务端数据目录。

### 通知

Web 使用 Browser Notification API，需要已打开且获得权限的页面。新 profile 默认关闭通知，用户启用并授权后打开通知 gate；权限失效时同步关闭界面偏好。

聚焦页面通过应用界面接收新邮件提示，后台页面显示系统通知；点击通知聚焦页面并打开目标。页面关闭期间，服务端继续维护通知决策、摘要和助手动态。

服务端通过 `web:notification` 提供浏览器通知内容，共享邮件事件保持桌面 payload。页面创建系统通知后发送鉴权回执，更新对应投递记录。

静默时段和后台提醒使用服务进程时区，容器时区通过 `TZ` 配置。通知文案随共享界面语言同步。

### 助手与模型访问

模型设置和对话由服务端加密保存，模型请求使用服务主机或容器的网络环境。本地模型地址指向服务所在环境。

页面刷新后可查看当前服务实例的运行状态和已保存结果；服务退出时结束进行中的模型请求并保存必要状态。助手提醒通过上述浏览器通知边界投递。

### MCP 连接

Web 通过服务端私有 Unix socket 提供 MCP，Windows 使用本地命名管道。stdio 桥与服务使用同一运行用户；浏览器负责配对确认与授权管理。远程客户端通过 SSH 等可信通道转发桥接进程 stdio，配置见 [README](README.md#mcp-桥接配置)。

配对、授权、限流、邮件工具和 stdio 协议使用共享实现。桥接凭据按客户端与服务端点保存在数据目录 `pebble-mcp/tokens.json` 中，使用共享的私有文件存储，以明文随完整数据卷备份。Unix 目录和文件权限分别为 0700、0600；同一运行用户下的程序共享本地访问边界。

服务持续运行时，已配对客户端按当前授权访问；浏览器在线状态影响配对确认与通知交互。

### OAuth

Web 使用浏览器 popup、HTTP callback、PKCE 和一次性 state。回调有效期为 5 分钟，关闭窗口或超时后返回服务端确定的处理结果；已接受的回调继续完成授权。

OAuth 客户端注册和回调 URL 使用 Web 部署配置，见 [.env.example](.env.example)。

### 浏览器交互

HTTP(S) 链接通过 `window.open()` 并携带 `noopener,noreferrer` 打开，`mailto:` 使用当前页面导航。允许的协议与共享规则一致。

应用快捷键复用共享前端，浏览器保留的快捷键由浏览器处理；界面展开和快捷键偏好保存在当前浏览器 profile 中。

### 版本与诊断日志

Web 应用显示版本来自根 `package.json`，Web crate 使用自身技术版本。

`read_app_log` 读取服务端数据目录 `logs/` 中的服务日志，返回脱敏的尾部内容。日志轮转由服务进程管理。

## 已确认的对齐缺口

当前无已登记的 Web 对齐缺口。同步与验证流程见[开发指南](DEVELOPMENT.md#上游同步)，条目按实际实现状态维护。

产品范围和移动端/PWA 边界统一维护在[开发指南](DEVELOPMENT.md#维护目标与范围)。
