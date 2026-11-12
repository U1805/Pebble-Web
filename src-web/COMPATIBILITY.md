# Pebble Web 对齐说明

文档导航：[Web 模块说明](README.md) · [开发与维护指南](DEVELOPMENT.md)。

本文只记录 `src-web` 与 `src-tauri` 之间的**有意差异**和**已确认缺口**。

默认规则如下。

- 业务语义默认以 `src-tauri` 为准，平台差异在本文逐项说明。
- Web 通过浏览器 transport 提供等价的命令参数、返回值、持久化、远端写回、恢复和事件语义。
- 业务规则复用共享实现，平台适配集中在 Web 边界。

## 上游兼容补丁

- `src-tauri` 和共享 crates 保持与 QingJ01/Pebble 上游同步。
- `src-web/patch/` 隔离经测试确认、需要兼容处理的上游问题。
- `src-web/src` 通过最小接入点调用补丁，保持与 Tauri 实现便于对照的结构。
- 补丁与上游公开 issue 的行为和根因对应时，文件名使用 `issueNNN_` 前缀；编号补齐三位。其他补丁按功能命名。

当前补丁如下。

| 补丁 | 适用场景与问题 | Web 行为 |
|---|---|---|
| `drafts.rs` | 账户缺少 Drafts 文件夹时，本地草稿的目录归属为空 | 创建并复用 `__local_drafts__`，使本地草稿在刷新后仍可访问 |
| `outgoing.rs` | 本地 Outbox/Sent 占位记录的 `thread_id` 为空，影响会话视图与回复归属 | 写入外发占位记录前按共享线程规则计算 `thread_id` |
| `archive.rs` | IMAP 使用 `__local_archive__` 归档后，服务器 INBOX 原件会被再次同步为活动记录 | 单封和批量归档要求服务器 Archive 目标，缺少目标时返回操作错误 |
| `batch_delete.rs` | 批量删除在远端移入 Trash 后仍统一软删除本地记录，pending 重放也会把已经位于 Trash 的普通删除误作本地软删除；离线永久删除还可能提前清除本地记录 | 操作前保存源目录语义，普通删除及重放均幂等移动到 Trash 并保持可见，只有原本位于 Trash 且远端确认成功的邮件才硬删除 |
| `folders.rs` | 首次远端同步前过滤本地目录，影响本地草稿和外发记录的可见性 | 首次同步前保留本地 Drafts/Outbox/Sent |
| `issue051_cloud_sync_locales.ts` | 自动 WebDAV 备份界面引用中英文 locale 中缺少的文案键，中文界面显示英文 fallback（[issue #51](https://github.com/QingJ01/Pebble/issues/51)） | 在 Web i18n 入口合并缺失的自动备份配置、校验和结果文案 |
| `sidebar_empty_accounts.ts` | 经典侧栏中，两个账户都尚无文件夹时 SidebarClassic 会在账户间反复自动切换，最终触发 React 最大更新深度错误 | Web 构建时只对 `SidebarClassic.tsx` 把空文件夹回退收敛到稳定的“全部邮箱”，并在上游代码变化时要求重新审查补丁 |
| `gmail_oauth.rs` | Gmail OAuth 授权请求缺少离线访问参数，refresh token 的获取依赖授权端默认行为 | Gmail 授权请求增加 `access_type=offline` 和 `prompt=consent`，确保首次授权和重新授权都取得 refresh token |

共享邮件层的已知限制包括：SMTP 回复邮件缺少 `Message-ID` / `References`、回复后未设置 IMAP `\Answered`，以及 IMAP IDLE 偶发漏掉首次事件。这些行为由共享 crates 负责，Web 统一复用对应的 SMTP/IMAP transport。

## 桌面专属功能

以下功能依赖桌面操作系统或 Tauri 宿主，Web 的可用状态和操作反馈如下。

| 功能 | Tauri 命令或能力 | Web 行为 |
|---|---|---|
| 开机启动 | `get_autostart_enabled` | 返回浏览器平台不可用状态 |
| 设置开机启动 | `set_autostart_enabled` | command 拒绝操作，页面恢复开关状态并提示“更新失败” |
| 启动后隐藏到托盘、关闭窗口行为 | 上游前端本地偏好及 Tauri window API | 本地 setter 经 shim 命令 `set_start_hidden_to_tray` / `set_web_keep_running_in_background` 返回操作错误，控件保持原状态并提示“更新失败”，同样覆盖状态栏按钮。启动时同步原生关闭守卫的 `set_keep_running_in_background` 在浏览器中执行安全 NOOP |
| 托盘菜单文案 | `set_tray_menu_labels` | 安全 NOOP |
| 启动时 mailto 队列 | `take_pending_mailto_urls` | 返回空队列 |
| 默认邮件客户端设置 | `open_default_mail_settings` | 提示该设置由桌面应用提供 |
| 原生标题栏主题同步 | `sync_titlebar_theme` | 浏览器使用页面自身样式 |
| 原生窗口控制与窗口事件 | `getCurrentWindow()` 的 `show` / `hide` / `close` / `minimize` / `toggleMaximize` / `onCloseRequested` / `onFocusChanged` | 窗口控制由浏览器管理；Web CSS 隐藏上游 `TitleBar`，Tauri window shim 执行安全 NOOP |
| 托盘注意力标记 | `clear_notification_attention` 对应的 tray attention | 返回 `attention_active: false` |

实现位置主要在：

```text
src-web/frontend/runtime/desktop.ts
src-web/frontend/runtime/desktop-preferences.ts
src-web/frontend/tauri/window.ts
```

## 浏览器等价实现

以下能力与桌面端目标相同，但 Web 使用浏览器或 HTTP 等价实现。

### Profile storage namespace

Tauri 根据桌面 profile 和 app data 目录生成 namespace。

Web 为单用户服务，shim 在登录前直接返回固定的 `web` namespace，为浏览器本地存储提供稳定作用域，并初始化新 profile 的通知关闭偏好。服务端同名 command 保持鉴权。

实现位置：

```text
src-web/src/profile.rs
src-web/frontend/runtime/invoke.ts
```

### 数据加密密钥

Tauri 通过 `CryptoService::init()` 从操作系统 credential store 读取或创建数据加密密钥。

Web 在服务端管理数据加密密钥，先读取 `PEBBLE_ENCRYPTION_KEY`，其次读取数据目录中的 `encryption.key`。

初次启动缺少密钥时，Web 生成密钥并保存到数据目录，再通过 `CryptoService::from_key()` 使用同一套加密格式。

实现位置：

```text
src-web/src/crypto.rs
src-web/src/state.rs
```

### 命令 transport

Tauri 使用 IPC。

Web 使用：

```text
POST /api/v1/command/{name}
```

Web transport 只转换顶层 command 参数名。

嵌套 DTO 继续遵循对应 Rust 类型自己的 Serde 规则。

HTTP 401 只表示 Pebble Web 登录会话无效。

邮件账户的 IMAP/SMTP/OAuth 认证错误作为 command 业务错误返回，Web 登录会话保持有效。

Tauri 直接序列化 `PebbleError`，Web 则把同一业务错误映射为 HTTP 状态与 JSON body。

Web 必须保留 `PebbleError` 变体中的原始 `message`，使共享前端的 `extractErrorMessage()` 与桌面端得到相同文本。

实现位置：

```text
src-web/frontend/runtime/invoke.ts
src-web/src/command_router.rs
```

### 事件

Tauri 使用 Tauri event bus。

Web 使用经过鉴权的 WebSocket。

浏览器 shim 保持 `listen()` 的事件名和 payload 形态兼容。只要仍有 listener 和有效 Web 登录 token，认证前或认证后的普通传输断线都会重连。服务端返回 4001 鉴权失败时，连接结束并回到登录流程。

实现位置：

```text
src-web/frontend/runtime/events.ts
src-web/frontend/tauri/event.ts
src-web/src/events.rs
src-web/src/realtime/
```

### Realtime preference

Tauri 在桌面进程存活期间把 realtime preference 应用到当前账户的长驻同步 worker。

Web 将 `realtime`、`balanced`、`battery`、`manual` 偏好加密持久化到服务端，保持与 Tauri 相同的同步间隔语义。

服务重启后会先恢复该 preference，再启动对应账户的长驻同步 worker。

`manual` 表示由用户手动触发同步。

实现位置：

```text
src-web/src/commands/sync_cmd.rs
src-web/src/sync_runtime.rs
```

### 系统通知

Tauri 使用操作系统通知。

Web 使用 Browser Notification API。

Web 提供新邮件和 snooze 到期通知。`mail:error` 等普通事件由应用界面处理。

共享的 `mail:new` 和 `mail:unsnoozed` payload 保持与 Tauri 一致。服务端另发 Web-only `web:notification` 事件传递浏览器通知正文和可选点击目标。

新邮件通知保持桌面端的 `Pebble - New Mail` 标题，并允许点击后打开对应邮件。snooze 到期通知保持 `Pebble - Snoozed Message` 标题，作为到期提醒展示。

桌面端进程启动后默认启用通知 gate。新的 Web profile 默认关闭通知，用户主动启用并授予浏览器权限后打开 runtime gate。权限拒绝或后续失效时，Web 会把关闭状态同步回共享 UI 偏好。

`get_notification_status` 在 Web 返回 `platform: "web"` 和 `app_id: null`。测试通知使用浏览器专用成功或权限错误文案。

Browser Notification 通过已打开且已授权的 Pebble Web 页面接收服务端事件。

实现位置：

```text
src-web/frontend/runtime/notifications.ts
src-web/src/commands/indexing.rs
src-web/src/snooze_watcher.rs
```

### OAuth 浏览器流程

Tauri 使用桌面 OAuth 回调流程。

Web 使用浏览器 popup、HTTP callback、PKCE 和一次性 state。

Web 的 pending state 只接受 5 分钟内到达的 callback。服务端在 callback 到达后保存 `processing / success / error` 流程状态。前端在 5 分钟点或 popup 提前关闭时查询该状态。callback 未到达时 command 超时或取消，已经到达时继续等待 token exchange 和账户写入，并返回服务端最终结果。

popup 关闭或超时判定会原子撤销仍处于 pending 的 state。callback 与撤销通过同一 pending 锁确定流程终态，账户创建以锁内确定的回调状态为准。

共享账户页面对 Gmail 和 Outlook 调用 `complete_oauth_flow`。

Web 的 `add_account` 创建 IMAP 和 POP3 账户并写入相应凭据；Gmail 和 Outlook 账户通过 OAuth 流程创建，使用对应的 token 存储格式。

OAuth token、proxy 更新和 refresh 通过相同的账户级锁串行持久化凭据。

debug/test 构建可设置 `PEBBLE_OAUTH_TEST_BASE_URL`，把 Gmail 和 Outlook 的
`authorize`、`token`、`userinfo` 请求指向独立可控测试服务。release 构建固定使用 Google 与 Microsoft 官方端点。

实现位置：

```text
src-web/src/oauth.rs
src-web/frontend/runtime/oauth.ts
```

### 文件下载

Tauri 返回实际保存路径。Web 使用鉴权 HTTP 下载和 Blob 保存，以 `save_to` 的 basename 作为 `anchor.download` 建议文件名，供共享 UI 表示下载完成。目录选择、重名处理和最终磁盘位置由浏览器管理。

`attachment:download-progress` 通过浏览器本地事件保持相同 payload。Web 下载端点将源文件限定在 Pebble 附件目录内。

实现位置：

```text
src-web/src/commands/attachments.rs
src-web/frontend/runtime/attachments.ts
```

### Compose 附件上传

Tauri 可以读取本地文件路径或字节。

Web 使用 `multipart/form-data` 上传到服务端暂存区，再进入与桌面端等价的 durable attachment/send 流程。

实现位置：

```text
src-web/src/commands/attachments.rs
src-web/frontend/runtime/attachments.ts
```

### 背景图片导入

Tauri 可以直接接收本地二进制参数。

Web 使用 multipart 上传图片。

背景图片写入和删除要求 Web 登录。图片读取端点供共享前端通过 CSS URL 访问，采用公开读取、随机文件名和目录限制的边界，仅提供背景目录中的 `background-{id}.{ext}` 文件。

实现位置：

```text
src-web/src/commands/appearance.rs
src-web/frontend/runtime/attachments.ts
```

### 外部链接

Tauri 使用系统 opener。

Web 对 HTTP(S) 使用带 `noopener,noreferrer` 的 `window.open()`，对 `mailto:` 使用当前页面导航。

两端都只允许：

```text
http
https
mailto
```

Web 使用 `noopener,noreferrer` 打开外部页面，仅将同步 JavaScript 异常作为 command 错误返回。`window.open()` 成功打开新上下文时也可能返回 `null`，其返回值按浏览器语义处理。

### 应用版本

桌面端版本来自上游应用版本。

Web 构建时从根 `package.json` 读取应用显示版本；`src-web` crate 使用自身的技术版本。

实现位置：

```text
src-web/build.rs
```

### 诊断日志

Tauri 的 `read_app_log` 读取桌面进程写入的 `pebble.log`。

Web 使用同一命令读取服务进程写入的数据目录 `logs/pebble-web.log`。

两端保持相同的日志尾部读取、大小上限、缺失文件和返回结构语义。

实现位置：

```text
src-web/src/main.rs
src-web/src/config.rs
src-web/src/commands/diagnostics.rs
```

## 已确认的对齐缺口

当前已确认的对齐缺口：无。

每次上游同步按[开发指南](DEVELOPMENT.md#上游同步)核对接口和业务语义，缺口条目随实现状态更新。

## 产品范围

对齐目标为单用户邮件工作流。多用户、用户管理页、Web Push、Web 专属安全审计页和部署管理页在产品范围之外。

移动端布局和可选 PWA 属于 Web 专属工作，实现顺序和边界见[开发指南](DEVELOPMENT.md#后续移动端与-pwa-边界)。

Docker、Compose、健康检查、备份和升级说明属于部署工程，配置与验收方法见[开发指南](DEVELOPMENT.md#部署与升级维护)。
