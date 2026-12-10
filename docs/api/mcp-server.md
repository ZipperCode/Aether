# Aether 内嵌 MCP Server 接入指南

Aether 在 `aether-gateway` 进程内原生嵌入了基于 **Streamable HTTP** 协议的 MCP Server（`crates/aether-mcp`），提供 **27 个工具**（工作流编排 + 完整基础 CRUD + 使用记录日志分析），覆盖供应商、号池、模型、路由、OAuth 账号池与运行日志排障。

---

## 1. 发布与启用说明

- **同镜像同步发布**：`aether-mcp` 已静态编译进 `aether-gateway`，随现有 GitHub Release 二进制包及官方多架构 Docker 镜像 `ghcr.io/zippercode/aether`（`linux/amd64`、`linux/arm64`）同步发布，无需额外部署独立容器或 Sidecar。
- **监听端口与路径**：复用网关主端口 `APP_PORT`（Docker 默认 `8084`，裸机默认 `8000`），同时挂载两个等价端点：
  - `POST/GET/DELETE /mcp`
  - `POST/GET/DELETE /api/mcp`
- **默认开启**：无需修改 `docker-compose.yml` 即可开箱使用。

### 环境变量

| 环境变量 | 默认值 | 说明 |
|---|---|---|
| `AETHER_MCP_ENABLED` | `true` | 设为 `false` / `0` / `no` / `off` 可完全关闭 MCP 路由挂载。 |
| `AETHER_MCP_BACKUP_DIR` | `/tmp/aether-mcp-backups` | 删 Key 前写入 `0600` 权限私有凭据归档的目录。Docker 默认容器 `read_only: true` 且挂载了 `/tmp` tmpfs；若需跨重启持久化归档，可挂载宿主机只读隔离卷并指向该路径。 |
| `AETHER_MCP_UPSTREAM_PROXY` | 无 | MCP 工具执行上游直连探活（如 `probe_upstream_matrix`、`probe_oauth_pool`、`triage_quota_and_health`）时默认使用的 HTTP/SOCKS 代理地址；也可在单次工具调用中通过 `proxy_url` 覆盖。 |
| `AETHER_MCP_ADMIN_BASE_URL` | `http://127.0.0.1:${APP_PORT}` | MCP 内部回环调用 Admin API 的基地址，通常保持默认即可。 |

---

## 2. 鉴权方式与最小权限 Management Token

MCP Server **不引入新密码体系**，所有请求透传 `Authorization: Bearer <management_token>` 交由 Aether 原生 Management Token 权限系统实时校验，按每次调用触发的 Admin API 路由执行细粒度鉴权。

### 创建步骤

1. 登录 Aether 管理控制台 → **系统 / 访问令牌（Management Tokens）** → 新建令牌。
2. 建议为不同运维职责或环境分别创建独立 Token，并勾选 IP 白名单与过期时间。
3. **只按需勾选最小权限域**（不要使用全权限 Token）。

### 按场景推荐勾选的权限域

| 运维场景 | 推荐勾选的权限域（Scope） | 无需勾选的高危域 |
|---|---|---|
| **只读排查与诊断**（查看供应商、调度审计、服务验证） | `system:read`、`providers:read`、`endpoints_manage:read`、`endpoints_health:read`、`models:read`、`pool:read`、`monitoring:read`、`provider_query:read`、`routing_profiles:read`、`usage:read` | 所有 `:write`/`:admin`、`billing`、`payments`、`users`、`wallets`、`management_tokens` |
| **供应商/模型/路由日常配置** | 在只读基础上增加：`providers:write`、`endpoints_manage:write`、`models:write`、`provider_query:write`、`provider_strategy:write`、`routing_profiles:write`、`pool:write`、`monitoring:write`（清路由缓存） | `billing`、`payments`、`users`、`wallets`、`management_tokens` |
| **号池分诊与 OAuth 账号池运维** | 在配置管理基础上增加：`provider_oauth:read/write`、`endpoints_manage:admin`（导出/批量删 Key、消费 Codex 重置卡）、`pool:admin` | `billing`、`payments`、`users`、`wallets`、`management_tokens` |
| **基础设施与客户端 Key 管理** | 按需追加：`proxy_nodes:read/write`、`api_keys:read/write`、`system:write` | `billing`、`payments`、`users`、`wallets`、`management_tokens` |

> 注：`management_tokens` 权限域默认不可分配给普通令牌，防止低权限令牌越权签发新令牌。

---

## 3. 客户端 Streamable HTTP 接入示例

多环境 / 多远程实例运维时，建议在客户端中为每个 Aether 实例配置**独立的 MCP Server 名称 + 独立 URL + 对应实例的 Management Token**，从物理配置上隔离生产与测试实例，防止操作错环境。

### 通用 JSON 配置（Claude Code / Cursor / Codex / 兼容 Streamable HTTP 的 MCP 客户端）

```json
{
  "mcpServers": {
    "aether-prod": {
      "type": "http",
      "url": "https://aether-prod.example.com/mcp",
      "headers": {
        "Authorization": "Bearer ${AETHER_PROD_MGMT_TOKEN}"
      }
    },
    "aether-staging": {
      "type": "http",
      "url": "https://aether-staging.example.com/mcp",
      "headers": {
        "Authorization": "Bearer ${AETHER_STAGING_MGMT_TOKEN}"
      }
    }
  }
}
```

> 若反向代理只转发 `/api/*` 路径到网关，可将 `url` 改为 `https://aether-prod.example.com/api/mcp`。

### 快速连通性自检（curl）

```bash
curl -sS -X POST "https://aether-prod.example.com/mcp" \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer ${AETHER_PROD_MGMT_TOKEN}" \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
      "protocolVersion": "2025-03-26",
      "clientInfo": { "name": "smoke-check", "version": "1.0.0" },
      "capabilities": {}
    }
  }'
```

收到包含 `protocolVersion` 与 `mcp-session-id` 响应头即表示连接与鉴权正常，随后可调用 `server_info` 确认 `registered_tools_count == 27`。

---

## 4. 27 个 Tool 分类速查表

### A. 观测、诊断与使用记录日志分析（5）

| Tool | 性质 | 用途 |
|---|---|---|
| `server_info` | 只读 | 返回网关版本、MCP 协议能力、已注册工具数与运行期配置摘要 |
| `inspect_provider` | 只读 | 全景查看单个供应商（摘要/端点/全量分页 Keys/模型/号池状态）或按条件筛选供应商列表 |
| `diagnose_scheduling` | 只读 | 汇总调度审计、路由预览与 trace 链路，定位模型未命中或异常降级原因 |
| `verify_serving` | 只读 | 对指定模型/供应商发起端到端推理与能力验证，输出可核验结果 |
| `analyze_usage_logs` | 只读 | 使用记录日志与运行分析：聚合失败画像/错误分布/慢请求/提供商性能/模型排行，支持按多维过滤查询记录、单条 `detail + trace` 调度链路下钻、活跃流式请求与管理审计日志 |

### B. 上游探测、接入与端点维护（4）

| Tool | 性质 | 用途 |
|---|---|---|
| `probe_upstream_matrix` | 只读 | 多 Key × 多协议格式 × 多模型并发探活矩阵，识别真实可用模型与客户端指纹规则 |
| `onboard_provider` | 变更（默认 `dry_run=true`） | 一站式创建供应商、端点、密钥与模型映射，活跃 Key > 3 自动启用 `pool_advanced: {}` |
| `upsert_provider_keys` | 变更（默认 `dry_run=true`） | 幂等批量新增/更新供应商 Key，按 SHA-256 去重并保留原 Key 配置 |
| `repair_provider_endpoints` | 变更（默认 `dry_run=true`） | 修正供应商端点 URL、协议格式与默认 body/header 规则并清缓存回读 |

### C. 模型映射与全局模型治理（3）

| Tool | 性质 | 用途 |
|---|---|---|
| `reconcile_model_mappings` | 变更（默认 `dry_run=true`） | 对齐上游模型清单与供应商/全局模型映射，修复错误别名与缺失绑定 |
| `sync_provider_model_lifecycle` | 变更（默认 `dry_run=true`） | 同步供应商模型上下线生命周期，清理已下线模型行 |
| `merge_global_models` | 变更（默认 `dry_run=true`） | 合并重复全局模型条目，保持供应商绑定与别名无损迁移 |

### D. 路由与号池调度（3）

| Tool | 性质 | 用途 |
|---|---|---|
| `manage_routing_profile` | 变更（默认 `dry_run=true`） | 增量合并路由分组 `config_json`（不覆盖未提及策略与规则） |
| `tune_provider_scheduling` | 查询 / 变更（写操作默认 `dry_run=true`） | 查看全站/单商号池实时状态、分值与预设目录（`pool_status`），调整调度预设、`pool_advanced`、failover 规则与单 Key 冷却/成本/周期重置 |
| `batch_manage_pool_keys` | 变更（默认 `dry_run=true`） | 分片（≤100）批量启停、调参或清理号池 Key |

### E. 健康分诊与去重合并（3）

| Tool | 性质 | 用途 |
|---|---|---|
| `triage_quota_and_health` | 变更（默认 `dry_run=true`） | 结合官方余额 API 与直连探活判定 Key 状态；删前强制落盘 `0600` 归档，周期限额仅禁用不删 |
| `audit_disabled_entities` | 只读 / 可选恢复（默认 `dry_run=true`） | 巡检已禁用供应商与 Key，识别可复通账号并可选受控重新启用 |
| `dedupe_and_merge_providers` | 变更（默认 `dry_run=true`） | 识别同上游重复供应商，执行合并并按 Key SHA-256 守恒校验防静默丢 Key |

### F. OAuth 账号池专项（3）

| Tool | 性质 | 用途 |
|---|---|---|
| `probe_oauth_pool` | 探活 / 变更（默认 `dry_run=true`） | 内存导出 OAuth 凭据探活：401 先刷新再判活、双模型区分 ToS 封号 / Verify 校验 / 单模型无权限；ToS 仅禁用写 note 保留申诉 |
| `import_and_rehome_oauth` | 变更（默认 `dry_run=true`） | `import_json`：实时探活去封号 + Gmail 去点/RT SHA-256 双重去重 + 自动分标准/高级池 + 回读防 401 `auto_removed`；`rehome`：导出→金丝雀验证→批量重导→RT SHA-256 守恒校验→分片删源→清源空壳模型 |
| `manage_codex_reset_credits` | 查询 / 变更（`consume` 默认 `dry_run=true`） | 查询 Codex 账号池重置卡余额、配额窗口与冷却态；带 `credential_generation` 围栏与幂等键受控消费并回读确认 |

### G. 基础设施与系统配置（2）

| Tool | 性质 | 用途 |
|---|---|---|
| `manage_proxy_nodes` | 查询 / 变更（写操作默认 `dry_run=true`） | 管理与测试手动代理节点 |
| `manage_client_keys_and_system` | 查询 / 变更（写操作默认 `dry_run=true`） | 管理客户端 API Key、系统配置项与系统只读状态检查 |

### H. 核心资源基础 CRUD（4）

| Tool | 性质 | 用途 |
|---|---|---|
| `manage_providers` | 查询 / 变更（写操作默认 `dry_run=true`） | 提供商与端点完整 CRUD：创建、改名/启停/代理/头/配置深合并、带活跃 Key 与路由引用检查的安全删除、端点增删改查 |
| `manage_provider_keys` | 查询 / 变更（写操作默认 `dry_run=true`） | 无需明文即可按 `key_id` 精准 CRUD：列表/详情（全脱敏）、RMW 修改、按 `key_ids` 启停、显式删 Key（强制先 `0600` 归档）、清除配额熔断/OAuth 失效标记 |
| `manage_provider_models` | 查询 / 变更（写操作默认 `dry_run=true`） | 提供商模型记录精准 CRUD：筛选查询、单条/批量创建、改 `global_model_id`/启停、单删/批删、精准维护 `endpoint_ids` 绑定 |
| `manage_global_models` | 查询 / 变更（写操作默认 `dry_run=true`） | 全局模型完整 CRUD：列表/详情、创建、RMW 编辑与 `model_mappings` 增删改（强制 Rust regex + 防降级校验）、带引用护栏删除、映射预览与归属提供商查询 |

---

## 5. 安全护栏说明

1. **默认 `dry_run: true`**：所有写操作工具默认仅做只读探查并返回 `DryRunPlan`（包含将执行的 HTTP 方法、目标路径与影响清单），只有显式传入 `"dry_run": false` 才会真正落库变更。
2. **绝不回显明文凭据**：导出或传入的 API Key、`access_token`、`refresh_token` 仅在内存中使用，所有返回值均经过脱敏（`mask_secret` / `sha256[:12]`）与全量递归密文清洗。
3. **关键破坏性操作硬围栏**：
   - `triage_quota_and_health` 删除死 Key 需同时显式传 `dry_run: false` 与 `allow_delete: true`，且强制先写入 `0600` 本地归档；
   - `probe_oauth_pool` 对 `tos_banned` 默认只禁用留档待申诉、对 `verify_required` 默认只报告计数、对 `model_not_entitled` 绝不下线整号；
   - `import_and_rehome_oauth(mode="rehome")` 必须 100% 通过目标池回读 RT `sha256[:12]` 守恒校验后，才允许删除源池 Key；
   - `manage_codex_reset_credits(action="consume")` 自动携带 `idempotency_key` 与 `expected_credential_generation` 防止凭据并发轮换误消费。
4. **变更后自动刷新缓存与回读**：写工具执行完成后会自动调用路由缓存失效接口并回读确认持久化结果。
