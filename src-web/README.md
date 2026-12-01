# Pebble Web 模块文档

项目定位、功能概览、Docker 部署和许可证见[仓库介绍](../.github/README.zh-CN.md)。本文提供 `src-web/` 的源码运行方式、服务配置和目录导航。

## 文档

- [开发与维护指南](DEVELOPMENT.md)：架构边界、上游同步、编码、验证和部署维护。
- [兼容性与差异台账](COMPATIBILITY.md)：平台差异、兼容补丁和已确认缺口。

## 从源码运行

以下命令在仓库根目录执行。需要 Rust stable、Node.js、pnpm 和当前平台的 Rust 原生构建依赖；Linux 依赖可参考 [Dockerfile](Dockerfile)，桌面构建另需 Tauri 系统依赖。

```bash
pnpm install --frozen-lockfile
pnpm exec tsc --noEmit -p src-web/tsconfig.json
pnpm exec vite build --config src-web/vite.config.ts
cargo build --locked -p pebble-web
```

按[部署说明](../.github/README.zh-CN.md#部署)和[环境变量示例](.env.example)设置进程环境。本地开发可设置 `PEBBLE_DATA_DIR=./.notes/web-data`、`PEBBLE_STATIC_DIR=./dist`，然后运行：

```bash
cargo run --locked -p pebble-web
```

服务在启动时读取进程环境；使用 `.env` 文件时，启动前将所需变量导入进程环境，配置调整后重启服务。上述流程使用构建后的静态前端，前端修改后重新构建并刷新页面。根目录 `pnpm dev` 用于 Tauri 开发。

浏览器启动页显示初始化和数据库升级状态。`GET /api/v1/startup` 提供公开启动状态；健康检查在初始化期间返回 503，就绪后返回 200。启动失败时查看服务日志，修复配置或数据后重启服务。

## 服务配置

登录必填配置见仓库部署说明，其余服务变量如下：

| 变量 | 用途与默认值 |
| --- | --- |
| `PEBBLE_PORT` | 服务端口，默认 `8080` |
| `PEBBLE_DATA_DIR` | 数据目录，默认 `/data` |
| `PEBBLE_STATIC_DIR` | 静态前端目录，默认 `./dist`；容器使用 `/app/dist` |
| `PEBBLE_SYNC_INTERVAL` | 同步基础间隔，默认 `300` 秒；实际行为同时遵循 realtime preference |
| `PEBBLE_ENCRYPTION_KEY` | 可选，64 个十六进制字符；默认读取或创建数据目录中的 `encryption.key` |
| `PEBBLE_OAUTH_REDIRECT_URL` | OAuth 回调的完整 URL，路径为 `/api/v1/oauth/callback` |
| `TZ` | 服务进程时区，影响静默时段和后台提醒；容器默认 UTC |

Gmail/Outlook 客户端配置见 [.env.example](.env.example)。Gmail Web 部署使用 **Web application** 类型的 OAuth 客户端，回调 URI 与部署配置保持一致。

## MCP 桥接配置

在设置 → 连接中开启 MCP，并使用页面提供的服务端点配置客户端。桥接进程与服务运行在同一主机或容器中，使用同一运行用户。容器部署可通过 Compose 转发 stdio：

```bash
docker compose exec -T --user pebble pebble-web /usr/local/bin/pebble-web --mcp --endpoint /data/mcp.sock --data-dir /data
```

从其他目录运行时，使用 `docker compose -f /absolute/path/docker-compose.yaml` 指定 Compose 文件。远程客户端可通过 SSH 执行服务主机上的同一命令并转发 stdio。配对在已登录的 Web 页面确认；传输和凭据边界见[兼容性说明](COMPATIBILITY.md#mcp-连接)。

## 目录

```text
src-web/
├── README.md          # 源码运行、配置和导航
├── DEVELOPMENT.md     # 开发与维护约定
├── COMPATIBILITY.md   # 平台差异、补丁和缺口
├── build.rs           # 应用版本等构建信息
├── src/               # 与 Tauri 对照的命令、业务装配和 Web 服务设施
├── frontend/          # Web 入口、Tauri shim 和浏览器 runtime
├── patch/             # 经确认的上游问题兼容补丁
├── tsconfig.json      # Web 类型检查
├── vite.config.ts     # Web 构建入口与模块 alias
├── Dockerfile
└── docker-compose.yaml
```
