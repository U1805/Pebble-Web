# Pebble Web 开发与维护指南

本文面向开发人员和 Agent，说明项目边界和维护方法。运行配置见 [README](README.md)，平台差异、补丁和已确认缺口见 [COMPATIBILITY](COMPATIBILITY.md)。维护依据是当前代码与现行文档。

## 维护目标与范围

唯一代码上游是 [QingJ01/Pebble](https://github.com/QingJ01/Pebble)。项目直接使用当前上游的 Rust crates 和 React 前端，把平台差异集中在 `src-web/`。

维护优先级是持续兼容上游。上游业务逻辑变化时，先接受新逻辑，再按新契约更新 Web 适配。

项目面向一名用户管理自己的邮箱，范围涵盖个人邮件工作流、浏览器适配和独立服务部署。多用户、用户管理页、Web 专属安全审计页、部署管理页和 Web Push 在产品范围之外。服务运行遵循下文的安全日志与部署要求。

Web 覆盖主要个人邮件工作流。每次上游同步后，通过接口核对、业务回归和运行验证确认 Tauri/Web 语义等价。

## 修改分类

编码前先判断改动属于哪一类：

| 类别 | 目的 | 主要位置 |
| --- | --- | --- |
| Tauri/Web 对齐 | 与当前桌面业务语义一致 | `src-web/src/`、`src-web/frontend/` |
| 浏览器等价实现 | 通过不同平台 API 达到相同业务目标 | `frontend/runtime/`、`frontend/tauri/` |
| 上游兼容补丁 | 为经测试确认的上游问题提供兼容处理 | `src-web/patch/` |
| Web 专属产品功能 | 移动端布局、可选 PWA 等 | Web 专属文件 |

开始修改前明确：当前 Tauri 行为、共享 crate 已有能力、是否确需修改上游目录、是否会产生第二套业务规则、需要更新的差异记录，以及验证业务结果的方法。

## 架构与代码组织

### 共享目录

`crates/`、`src/` 和 `src-tauri/` 以上游为准。Web 通过路径依赖、前端构建入口和 shim 直接复用共享核心、React 页面与 SMTP/IMAP transport，平台差异集中在 `src-web/`。

根 Cargo workspace 直接包含 `src-web`，Web crate 通过路径依赖复用共享核心。`tests/` 主要保留上游前端测试；Web 专属回归应尽量放在 `src-web/` 对应模块附近。

### Rust 服务

`src-web/src/` 尽量按 `src-tauri/src/` 的路径组织，把桌面实现当作维护索引。例如上游修改 `commands/messages/flags.rs`，就检查 Web 的对应文件。

Web 独有基础设施可以独立组织，包括 `auth.rs`、`config.rs`、`crypto.rs`、`error.rs`、`oauth.rs`、`sync_runtime.rs` 和 `browser_notifications.rs`。其余业务路径保持与 Tauri 便于对照的组织方式。

### 前端平台边界

共享 `src/` 保持平台无关，浏览器能力由 Web 构建入口注入。Web 构建通过 [vite.config.ts](vite.config.ts) 将 `src/main.tsx` 对 `./App` 的引用替换为 `frontend/ui/WebApp.tsx`，并配置模块 alias：

```text
@tauri-apps/api/core
@tauri-apps/api/event
@tauri-apps/api/app
@tauri-apps/api/path
@tauri-apps/api/window
@/lib/i18n
```

Tauri API 指向 `frontend/tauri/` 的 shim，再调用 `frontend/runtime/`。WebApp 负责登录、通知和浏览器环境包装；Web CSS 也从这个边界进入。

平台选择统一放在 Web 入口、构建配置和 shim 中，共享组件使用一致的业务接口。

## Command 与 Event 契约

桌面使用 Tauri IPC，Web 使用 `POST /api/v1/command/{name}`。同一业务动作保持相同命令名、参数含义和返回语义。

每个命令至少核对：名称、必填/可选参数及默认值、返回值、错误文本与类别、SQLite 持久化、远端写回、pending operation、失败恢复、后台 worker、并发和事件。

transport 只将顶层 command 参数名从 camelCase 转成 snake_case。嵌套 DTO 遵循其 Rust 类型的 Serde 规则。业务 DTO 复用上游名字和类型；Web 专用 DTO 用于 transport、认证或浏览器边界。

Web 的事件通过鉴权 WebSocket 传输，shim 保持 Tauri 风格的 `listen()`。事件名和 payload 以 Tauri 为准；envelope 元数据与业务 payload 分开处理，payload 字段严格遵循桌面契约。

开机启动、托盘、原生窗口和默认邮件客户端设置按浏览器能力返回可用状态、操作错误或安全 NOOP。平台无关的业务功能提供实际实现及对应副作用。具体行为以 [COMPATIBILITY](COMPATIBILITY.md) 为准。

## Web 运行边界

### 会话与安全

当前服务为单用户部署，JWT 的 `sub` 固定为 `admin`。登录密码和签名密钥来自 `PEBBLE_PASSWORD`、`PEBBLE_JWT_SECRET`。登录后使用 Bearer token 调用业务 command；公开健康检查和登录是明确的例外。

HTTP 401 只表示 Web 会话无效。IMAP、SMTP 和 OAuth 认证失败按邮件业务错误处理，Web 登录会话保持有效。错误映射应保留共享 `PebbleError` 的原始消息。

新增实现必须遵守这些边界：

- 业务 command 默认鉴权，公开资源例外必须明确限制范围。
- 诊断日志记录运行状态与脱敏错误；密码、OAuth token/secret 和邮件正文仅用于业务处理与存储。
- 上传和下载限制在受控数据目录，客户端路径经服务端校验和规范化。
- OAuth state 一次性使用且有过期时间；回调、取消和超时通过同一 pending 锁决定流程终态。
- 使用高熵 JWT secret，替换默认密码；正式远程部署使用 HTTPS。
- 应用权限限于邮件服务所需的网络与数据访问，宿主机管理由部署环境负责。

### 数据与加密

服务默认数据目录为 `/data`，可通过 `PEBBLE_DATA_DIR` 修改。主要内容包括 `pebble.db`、`attachments/`、`index/`、`logs/`、背景图片和 `encryption.key`。

数据格式复用共享 `CryptoService`。Web 优先读取 `PEBBLE_ENCRYPTION_KEY`，然后读取数据目录的 `encryption.key`，都不存在时生成并持久化新密钥。Web 密钥读取逻辑位于 `src-web/`，共享 `pebble-crypto` 负责加密格式与算法。

### 后台任务

服务端承担同步、实时 worker、pending 重放、索引更新、Snooze、规则、OAuth refresh 和自动 WebDAV 备份。它们在服务进程中按配置独立运行。

Web 将 realtime preference 加密持久化，重启后先恢复偏好再启动同步 worker。`manual` 表示手动触发同步。启动时先完成搜索恢复或重建，再启动同步和 pending worker。

Browser Notification 用于新邮件和 Snooze 到期通知，要求至少一个已打开且获授权的页面。普通 `mail:error` 作为应用事件处理。

### OAuth 与文件

Gmail/Outlook 使用 popup、HTTP callback、PKCE 和一次性 state。token refresh、代理更新和账户凭据更新必须保持账户级并发保护。普通 `add_account` 只创建 IMAP/POP3 账户，OAuth 账户经 `complete_oauth_flow` 创建。

上传使用 multipart，进入受控暂存区和 durable attachment 流程。下载使用鉴权 HTTP 与 Blob，返回浏览器建议文件名；最终保存位置由浏览器管理。

OAuth 取消/超时、文件边界、通知权限及其他平台细节统一维护在 [COMPATIBILITY](COMPATIBILITY.md)。

## 上游兼容补丁与差异台账

`patch/` 用于经过测试确认的上游问题。一般 Web 适配和产品需求按[修改分类](#修改分类)放入对应模块。新增补丁应满足：问题来自上游行为、Web 正常使用需要修复、接入足够薄、有复现或测试证据，并已登记在 [COMPATIBILITY](COMPATIBILITY.md)。上游修复同一根因后优先移除本地补丁。

补丁与上游公开 issue 的根因对应时，使用 `issueNNN_` 前缀。其他补丁按功能命名。补丁文件名、适用场景和行为统一维护在差异台账中。

共享 SMTP/IMAP 的已知限制也在差异台账记录。Web 继续复用共享 transport；确需兼容处理时，先验证补丁可以通过很薄的接入层完成。

差异台账记录补丁、桌面专属功能、浏览器等价实现和已确认的对齐缺口。缺口条目随当前实现更新，完成对齐后删除对应条目。

## 文档维护

现行文档说明当前架构、行为、配置和维护规则。实现变化时，直接更新对应段落和条目，使内容与代码保持一致。优先以当前行为为主语，写清功能、适用条件、操作方式和验证要求。

变迁历史由 Git 和 CHANGELOG 记录；执行计划、固定 SHA、变更处置及验收结果放在 `.notes/`。仓库介绍、模块说明、开发指南和兼容性台账各自维护对应主题，通过链接互相引用。

## 上游同步

长期分支为 `upstream` 和 `web`：前者跟随原作者 Pebble，后者保留 Web 适配。执行前检查 `git remote -v`、`git branch -vv`，从原作者 remote 获取目标提交，并核对跟踪分支的来源和 SHA。

1. 确认工作区状态，记录旧上游、旧 Web 和本次目标 SHA，固定同步范围。
2. 获取原作者 Pebble 的上游提交，校验祖先关系，将上游跟踪分支 fast-forward 到目标。
3. 从 Web 创建同步分支；可在被忽略的 `.worktrees/` 下创建独立 worktree。
4. 将上游 merge 到同步分支，保留历史；冲突时优先保留上游业务逻辑，再适配 Web。
5. 对照变更的 Tauri 路径更新 `src-web/`，逐项核对补丁是否仍然必要。
6. 运行针对变化的回归及完整验证，检查旧数据升级和失败恢复。
7. 更新差异台账和必要升级说明，再审查并合入 `web`。

同步时至少检查：

```text
src-tauri/src/lib.rs
src-tauri/src/commands/**
src-tauri/src/realtime/**
src-tauri/src/events.rs
src/lib/api.ts
crates/pebble-mail/**
crates/pebble-store/**
crates/pebble-oauth/**
crates/pebble-rules/**
数据库 migration、Cargo feature 与锁文件
```

核对 command 的增删、参数默认值、返回值和错误，event 名及 payload，worker 生命周期，持久化/远端写回，OAuth refresh 和并发。账户同步范围更新通过账户级生命周期锁串行执行：等待原 worker 终止、持久化新范围、启动 worker。每次合并都要对照新的桌面实现检查 Web 命令和后台任务的业务语义。

个人执行计划和验收记录放在被忽略的 `.notes/`。独立 worktree 需要通过原路径读取这些本地记录。

## 测试与构建

以下命令在仓库根目录执行。先记录基线，区分已有失败与新引入的失败。根据变更选择有业务意义的回归，再完成所需检查。

```bash
cargo check --locked -p pebble-web --all-targets
cargo test --locked -p pebble-web --all-targets
cargo build --locked -p pebble-web
pnpm test
pnpm exec tsc --noEmit -p src-web/tsconfig.json
pnpm exec vite build --config src-web/vite.config.ts
```

完整上游同步还应检查共享核心和桌面宿主：

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --all-targets
pnpm build:frontend
pnpm build
```

桌面构建需要当前平台的 Tauri 系统依赖；其他平台打包由对应环境验证。根 `pnpm build:frontend` 使用桌面 Vite 配置，Web 构建使用上面显式指定的配置。

根 `tsconfig.json` 只 include `src/`；Web 使用 `src-web/tsconfig.json` 同时检查共享前端及 Web shim、runtime、补丁和构建配置。Docker 构建使用同一配置，并分别执行 TypeScript 检查与 Vite 构建。

Web Rust 测试与模块放在一起；Web 前端回归位于 `src-web/frontend/` 和 `src-web/patch/`。接口检查覆盖 command 名称、参数和返回值，业务回归覆盖 runtime、SQLite、远端调用次数和失败恢复。真实收发验收使用受控账户和收件人，模拟测试按其实际覆盖范围记录结果。

验证记录区分代码审查、编译、测试和实际运行；未执行的检查明确标记“未执行”。行为修改与无关格式整理分别提交。

## 部署与升级维护

部署配置提供 Docker 多阶段构建、非 root 运行用户、Compose 数据卷、健康检查和 GHCR 镜像发布。

从源码构建本地镜像：

```bash
docker build -f src-web/Dockerfile -t pebble-web:local .
```

[Docker workflow](../.github/workflows/docker.yml) 在匹配版本 tag 或手动触发时构建并发布 amd64/arm64 镜像，检查请求版本与根 `package.json` 一致，生成版本标签和 `latest`。每次发布分别记录构建、推送和部署验收结果。

[CI](../.github/workflows/ci.yml) 在 `master` 的 push/PR 时执行 workspace Rust 检查、前端测试和桌面打包。`web` 分支的同步验收由维护者运行本节列出的完整验证；Docker workflow 负责镜像构建与发布。

Web 应用显示版本由 `build.rs` 从根 `package.json` 读取；Web crate 的技术版本可以不同。升级时保持 workflow 的手动版本默认值与应用版本一致。

部署验收检查健康接口、登录、静态资源、WebSocket、数据卷权限与重启恢复。远程反向代理应提供 HTTPS 并支持 WebSocket。Docker、宿主机服务和反向代理由部署环境管理。

数据库升级前停止服务，保存一致的完整数据卷快照、配置、旧镜像 digest 和对应加密密钥；使用外置 `PEBBLE_ENCRYPTION_KEY` 时另行保管它。设置备份用于恢复账户与应用配置；邮件正文和附件的完整恢复依赖数据卷快照。

使用隔离的数据副本演练升级，并将测试实例的远端操作限制在受控账户内。回退时恢复升级前的镜像、数据快照和对应密钥；远端邮件操作的结果独立于本地回退，升级后产生的新数据需另行保全。

## 后续移动端与 PWA 边界

移动端适配聚焦主要邮件流程。共享前端的 App Shell、Sidebar、Inbox、Settings 和 StatusBar 以桌面布局为主；`frontend/ui/web.css` 负责浏览器中的桌面 TitleBar 隐藏。

优先仅修改 Web CSS，使约 390–430px 宽度下的主要流程可操作。允许用 `!important` 和 `:has()` 覆盖上游 inline style；可尝试 48px 图标侧栏、详情打开时隐藏列表、窄屏设置布局、看板横向滚动、`100dvh` 和安全区 inset，Compose 继续利用已有响应式规则。

移动端页面复用共享 React 组件。主要邮件流程在窄屏下可靠可用后，再开展 PWA 工作。

最小 PWA 范围包括 Manifest、图标、standalone display、安装支持及静态资源 Service Worker。Service Worker 的缓存对象限于静态资源，登录响应、邮件 API、正文等敏感业务数据通过在线请求获取。

## 新参与者阅读顺序

1. [README](README.md) 和本指南。
2. [COMPATIBILITY](COMPATIBILITY.md)。
3. `vite.config.ts`、`frontend/runtime/invoke.ts`、`frontend/runtime/events.ts`。
4. `src/command_router.rs`、`src/state.rs`、`src/sync_runtime.rs`。
5. `patch/` 和当前任务对应的 `src-tauri` 实现。

评审重点是共享目录与上游一致、Web 适配层薄、业务结果等价，以及验证证据清楚。
