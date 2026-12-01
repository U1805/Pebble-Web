# Pebble Web 开发与维护指南

本文面向开发人员和 Agent，说明项目边界和维护方法。运行配置见 [README](README.md)，平台差异、补丁和已确认缺口见 [COMPATIBILITY](COMPATIBILITY.md)。

## 维护目标与范围

唯一代码上游是 [QingJ01/Pebble](https://github.com/QingJ01/Pebble)。项目直接使用上游 Rust crates 和 React 前端，将 Web 平台适配集中在 `src-web/`，保持长期同步能力。

上游业务逻辑变化时，先接受新逻辑，再按新契约调整 Web 适配。接口核对、业务回归和实际运行共同确认两端语义。

项目面向一名用户管理自己的邮箱，涵盖个人邮件工作流、浏览器适配和独立服务部署。多用户、用户管理页、Web 专属安全审计页、部署管理页和 Web Push 属于范围外需求。MCP 配对、账户授权和调用记录属于共享邮件业务。

## 修改分类

编码前先明确改动的性质及其位置：

| 类别 | 目的 | 主要位置 |
| --- | --- | --- |
| Tauri/Web 对齐 | 保持桌面业务语义 | `src-web/src/`、`src-web/frontend/` |
| 浏览器等价实现 | 使用平台 API 完成同一业务目标 | `frontend/runtime/`、`frontend/tauri/` |
| 上游兼容补丁 | 处理经验证的上游问题 | `src-web/patch/` |
| Web 专属产品功能 | 移动端布局、可选 PWA 等 | Web 专属文件 |

修改前检查当前 Tauri 行为和共享 crate 能力，确定平台差异、适配位置、需要维护的差异条目，以及验证业务结果的方法。

## 架构与代码组织

### 共享目录

`crates/`、`src/`、`src-tauri/` 和共享测试以上游为准。Rust 核心通过路径依赖复用；React 页面通过 Web 构建入口和 shim 复用。

根 Cargo workspace 包含 `src-web`。Web 专属代码和回归集中在 `src-web/`。

### Rust 服务

`src-web/src/` 的业务路径尽量对应 `src-tauri/src/`。上游修改某个命令或业务模块时，可以在 Web 的对应路径直接核对其参数、执行流程与平台差异。

共享 crate 提供的业务能力直接调用。上游可独立编译的纯 Rust 模块可通过路径模块引用；与 Tauri 宿主耦合的代码在对应 Web 模块中显式适配。`build.rs` 负责应用版本等构建信息。

命令入口负责参数解析和结果转换，HTTP 层统一鉴权。业务执行使用有类型的参数和共享业务错误，供命令与后台任务调用。SQLite、文件和加密工作通过 blocking helper 执行，远端网络请求在异步阶段执行。

Web 服务基础设施可独立组织，包括会话、配置、加密、路由、启动状态和任务生命周期。同一账户的范围变更、文件夹操作与同步任务保持串行协调，OAuth 凭据更新使用账户级并发保护。

### 前端平台边界

共享 React 使用一致的业务接口。`vite.config.ts` 注入 WebApp 入口，并将 Tauri API 指向 `frontend/tauri/` 的 shim，再由 `frontend/runtime/` 实现 HTTP、WebSocket 和浏览器调用。

登录、浏览器通知和 Web 样式从 Web 入口接入。平台选择集中在入口、构建配置和 shim 中。

## Command 与 Event 契约

Tauri 使用 IPC，Web 使用 `POST /api/v1/command/{name}`。同一业务动作保持相同命令名、参数含义、默认值和返回语义。

每次对齐核对命令的错误、持久化副作用、远端写回、pending operation、失败恢复、并发、后台任务和事件。业务 DTO 复用上游名字和类型，Web 专用 DTO 用于 transport、认证和浏览器边界。

transport 将顶层 command 参数名从 camelCase 转成 snake_case；嵌套 DTO 遵循对应 Rust 类型的 Serde 规则。业务错误保留共享 `PebbleError` 的原始消息。

Web 事件通过鉴权 WebSocket 传输，shim 保持 Tauri 风格的 `listen()`。事件名称和业务 payload 与桌面一致，envelope 元数据单独处理。

桌面专属能力和浏览器等价行为逐项维护在 [COMPATIBILITY](COMPATIBILITY.md)。

## Web 运行边界

### 会话与数据

服务采用单用户登录，密码和签名密钥来自 `PEBBLE_PASSWORD`、`PEBBLE_JWT_SECRET`。业务 API 使用 Bearer token 鉴权；健康检查、登录和公开启动状态各有明确访问范围。

HTTP 401 表示 Web 会话无效。邮件服务器与 OAuth 认证错误作为邮件业务错误处理，保留 Web 会话。

运行与部署遵循以下边界：

- 业务 command 默认鉴权，公开资源明确限定内容和路径。
- 日志记录运行状态与脱敏错误，敏感内容保存在对应业务存储中。
- 文件上传、下载与清理限定在受控目录，服务端校验客户端路径。
- OAuth state 一次性使用并设有效期，回调与取消竞争保持唯一处理结果。
- 部署使用高熵 JWT secret 和独立密码，正式远程访问使用 HTTPS。
- 宿主机及反向代理管理由部署环境负责。

数据格式复用共享 `CryptoService`。Web 从环境变量或数据目录读取加密密钥，首次启动时按配置生成并持久化。完整数据卷和对应密钥共同构成恢复依据，配置见 [README](README.md#服务配置)。

### 后台任务

同步、索引、待发送邮件和提醒由服务进程持有，浏览器页面的生命周期独立于这些任务。需要恢复的状态保存在服务端，启动时按共享规则恢复。

服务实例统一管理后台任务与连接。退出时停止接收新工作，完成执行中任务的必要持久化收尾，并等待资源释放。嵌入调用通过返回的任务所有者等待退出。

通知的浏览器投递条件、MCP 本地连接和文件传输行为见 [COMPATIBILITY](COMPATIBILITY.md#浏览器等价实现)。

## 上游兼容补丁与差异台账

`patch/` 隔离经测试确认的上游问题。新增补丁应有明确根因、正常使用需求、复现或测试证据，以及足够薄的接入点；同时登记到 [COMPATIBILITY](COMPATIBILITY.md)。一般平台适配按修改分类进入对应模块。

与上游公开 issue 根因一致的补丁使用 `issueNNN_` 前缀，其他补丁按功能命名。上游修复同一根因后，移除相应本地补丁。

台账维护当前补丁、平台差异、共享层已知限制和对齐缺口。每次同步重新判断条目是否仍然成立，已解决缺口直接删除。

## 文档维护

仓库介绍维护项目定位与能力概览；模块 README 维护运行、配置和导航；本指南维护架构边界与维护规则；兼容性台账维护当前差异和缺口。各文档通过链接引用对应主题。

现行文档描述读者需要了解的当前行为、外部契约和稳定约束。局部算法、锁和内部状态的解释贴近实现与测试。更新时直接修订相关段落，并以当前功能或职责为主语。

版本历史由 Git 和 CHANGELOG 承载；同步计划、固定 SHA、决策过程和验收证据放在被忽略的 `.notes/`。

## 上游同步

长期分支为 `upstream` 和 `web`。执行前检查 remote 与分支跟踪关系，从原作者 Pebble 获取目标提交并校验来源。

1. 确认工作区，记录旧上游、旧 Web 和本次目标 SHA，固定同步范围。
2. 校验祖先关系，将上游跟踪分支 fast-forward 到目标。
3. 从 Web 创建同步分支，可在被忽略的 `.worktrees/` 中建立独立工作区。
4. merge 上游并保留历史；冲突以上游业务逻辑为准，再调整 Web。
5. 对照变更路径核对命令、事件、存储迁移、任务生命周期和补丁必要性。
6. 完成相关回归、构建和运行验收，验证旧数据升级与失败恢复。
7. 修订当前差异和必要使用说明，审查后合入 `web`。

核对范围包括 Tauri 注册入口、命令、事件与后台任务，共享前端 API，邮件、存储、OAuth、规则、通知和 MCP crates，以及数据库迁移、Cargo feature 和锁文件。

执行计划与验收记录保存在 `.notes/`；独立 worktree 通过原路径读取这些本地材料。

## 测试与构建

以下命令在仓库根目录执行。根据变化选择能验证业务结果的回归，再完成相应检查：

```bash
cargo check --locked -p pebble-web --all-targets
cargo test --locked -p pebble-web --all-targets
cargo build --locked -p pebble-web
pnpm exec vitest run --config src-web/vite.config.ts src-web
pnpm exec tsc --noEmit -p src-web/tsconfig.json
pnpm exec vite build --config src-web/vite.config.ts
```

完整上游同步还检查共享核心、共享前端和桌面宿主：

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --all-targets
pnpm test
pnpm build:frontend
pnpm build
```

桌面打包需要当前平台的 Tauri 系统依赖，其他平台在对应环境验证。Web 使用独立的 TypeScript 和 Vite 配置，覆盖共享前端及 Web 入口、shim、runtime 和补丁。

Web 回归重点覆盖 transport、平台行为、服务端任务和持久化副作用。测试应验证可观察的结果，围绕独立风险选择场景；共享规则优先使用其已有测试。真实收发使用受控账户与收件人，迁移场景使用明确版本的旧库。

[Web CI](../.github/workflows/web.yml) 执行 Web 检查与共享前端测试，并作为镜像发布前置检查。验证证据区分审查、编译、自动测试和实际运行，记录实际覆盖范围；未执行的项目标明状态。

## 部署与升级维护

Docker 提供多阶段构建、非 root 用户、持久数据卷和健康检查。源码镜像构建命令：

```bash
docker build -f src-web/Dockerfile -t pebble-web:local .
```

[Docker workflow](../.github/workflows/docker.yml) 在版本 tag 或手动触发时发布 amd64/arm64 镜像，校验请求版本与根 `package.json` 一致。应用显示版本取自根包版本，Web crate 保留自身技术版本；发布配置与应用版本共同维护。

部署验收覆盖健康检查、登录、静态资源、WebSocket、数据卷权限和重启恢复。远程反向代理提供 HTTPS 与 WebSocket 支持。

升级前停止服务，保存一致的完整数据卷、配置、旧镜像 digest 和对应密钥；外置 `PEBBLE_ENCRYPTION_KEY` 单独保管。设置备份用于账户与应用配置恢复，正文和附件的完整恢复依赖数据卷快照。

使用隔离数据副本演练升级，远端操作限定在受控账户内。回退时恢复匹配的旧镜像、数据快照和密钥，同时保全升级后新增数据及已发生的远端邮件操作结果。

## 后续移动端与 PWA 边界

移动端复用共享 React 和响应式布局，Web 特有样式放在 `frontend/ui/web.css`，优先验证约 390–430px 宽度下的主要邮件流程。Web CSS 可覆盖共享 inline style，保持平台调整集中。

PWA 范围包括 Manifest、图标、standalone display、安装支持及静态资源 Service Worker。敏感业务数据通过在线请求获取，Service Worker 缓存限于静态资源。主要邮件流程在窄屏可靠可用后开展 PWA 工作。

## 新参与者阅读顺序

1. [README](README.md) 和本指南。
2. [COMPATIBILITY](COMPATIBILITY.md)。
3. Web 构建入口、`frontend/runtime/invoke.ts` 和 `frontend/runtime/events.ts`。
4. `src/command_router.rs`、`src/state.rs` 和服务生命周期模块。
5. 当前任务对应的 Tauri/Web 模块与相关补丁。
