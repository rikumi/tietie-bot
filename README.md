# tietie-bot (Rust / RIIR)

`tietie-bot` 的完整纯 Rust 重写版本，与现有 `config.json`、`database.db` 及媒体缓存目录（`cache/xmedia`）保持完全兼容，除 `rusqlite` 内置 SQLite 外无外部 C 运行时依赖。

## 已完成模块

- **配置与脱敏日志**：`src/config.rs`、`src/log_sink.rs`（100% 兼容 `config.json` 与 Telegram LogSink 敏感词脱敏、429 退避及缓冲发送）
- **SQLite 全量兼容层**：`src/db/`（兼容全部 14 张表，包含 `bridge_v2` 桥接组、互斥锁 + `BEGIN IMMEDIATE` 事务、并查集连通性迁移及迁移报告分块格式化）
- **客户端抽象与桥接内核**：`src/clients/mod.rs`（UTF-16 实体渲染、`ReactionStack`、`ClientSet` 桥接组消息等价组、被踢/移出二次核验 + 通知同组其余会话 + 自动移出 `bridge_v2`）
- **全部 5 个平台客户端**：
  - **Telegram** (`src/clients/telegram.rs`)：原生 Bot API 长轮询、发送/编辑/删除/reaction、媒体组、头衔管理与变更监听、429 重试、媒体回退与在群核验
  - **Discord Bot** (`src/clients/discord_bot.rs`)：原生 Gateway v10 + REST v10、Webhook 假人、Markdown 实体渲染、空消息兜底、`ReactionStack` 与被踢核验（排除 `50013`）
  - **Discord UserBot** (`src/clients/discord.rs`)：原生 Gateway v9 + REST v9、Chrome `super_properties`、防水模式、不可恢复关闭码止损、Snowflake nonce 与被踢核验
  - **Matrix** (`src/clients/matrix/`、`src/db/matrix_federation.rs`)：原生 CS API sync/自动入房、媒体上传与下载、HTML 实体渲染、429 `M_LIMIT_EXCEEDED` 重试、reaction 引用计数防 `M_DUPLICATE_ANNOTATION` 与被踢核验；固定内置基于 Ruma（`ruma-common`、`ruma-signatures`、`ruma-state-res`）的轻量级 Matrix 联邦假人服务器（域名自动取自 `server.host`，Ed25519 密钥自动生成持久化至 `matrix-federation.key`），支持双向 `X-Matrix` 验签、两阶段入房/退房、跨平台成员列表提前布置与进退同步、假人昵称后缀（`matrix.puppetDisplaynameSuffix`，默认 `" ({platform})"`，对 Telegram 渲染为 `" (Telegram)"`）与头像同步、State Resolution v2、DAG 缺失事件补齐与被动回查、认证联邦媒体代理（Matrix v1.11+）及出站退避重试队列
  - **Twitter XChat** (`src/clients/twitter/`)：纯 Rust Thrift 编解码、`XSalsa20Poly1305`、P-256 ECDH/ECDSA、`AES-128-GCM` (16 字节 IV) 会话密钥解包、HKDF-SHA256、纯 Rust `crypto_secretstream_xchacha20poly1305`（已与原 Node.js `libsodium-wrappers` 字节级交叉验证）、启动 403 自愈、`ct0` 轮换重试、FFmpeg GIF 转码（`src/utils/ffmpeg.rs`）与 SSRF 防护链接预览抓取
- **Axum HTTP 服务** (`src/server/mod.rs`)：404 静默、放行请求脱敏日志、`/`、`/discord-invite`、`/s/{id}`、`/xmedia/{file}`、`/mxc/{server}/{id}`、`/github-webhook`、`/f/{file}`、`/tavatar/{uid}`、`/tgmoji/{id}`、`/tgs/{id}`、`/tgsuniq/{id}`
- **全量命令集（28 个指令 + 通用处理器）**：`add_drink`, `autodel`, `autoreact`, `bridge`, `count`, `del`, `drink`, `eat`, `echo`, `expand`, `jieba`, `live`, `me`, `msginfo`, `nbnhhsh`, `paren`, `pick`, `pk`, `privacy`, `reactions`, `repeat`, `roll`, `s`, `set_video`, `tag`, `tietie`, `update` (`update_receiver`), `webhook`，以及自动回应、括号平衡、感叹句复读、视频指令响应与非 ASCII 贴贴

## 运行与测试

```bash
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

运行时可通过环境变量覆盖配置文件和数据库路径：

```bash
TIETIE_CONFIG=/path/to/config.json TIETIE_DB=/path/to/database.db ./target/release/tietie-bot
```
