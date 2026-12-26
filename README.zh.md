# Synora

Synora 是一个用 Rust 编写的**镜像同步引擎**：统一管理「什么时候同步、在哪台机器同步、
用什么工具同步、同步到哪、如何记录与恢复」。设计参考
[tunasync](https://github.com/tuna/tunasync)（清华大学 TUNA）、
[Yuki](https://github.com/ustclug/yuki)（中国科学技术大学 LUG）与
[tsumugu](https://github.com/taoky/tsumugu)，并采用了它们在生产环境中的成熟做法：

- **tunasync**：Manager + Worker 架构、rsync 参数约定（`success_exit_codes` 23/24、
  `--safe-links --timeout=120` 等）、脚本环境变量（`SYNORA_*`）、
  manager/worker 之间明文或证书加密、`mirror_subdir`、tunasync.json 兼容输出、
  感谢 TUNA 的 tunasync / tunasync-scripts
- **Yuki**：SQLite 存储、`yukictl reload` 式热重载、每仓库 cron 调度
- **tsumugu**：HTTP 目录镜像的容错语义（单文件失败跳过、忽略软链接；连接超时 30s、空闲读取超时 120s）

> 本项目为 tunasync / Yuki / tsumugu 的再实现与演进，在此向上述项目的作者与维护者
> 致以感谢。

## 特性

- **不漂移调度**：cron / 每日 / 每周 / 间隔 / 启动 / 手动；间隔从固定锚点计算，
  重启不漂移；任务级时区（DST 正确）；离线错过调度点按 misfire 策略处理
- **Manager + N Worker** 采用拉取模型。任务租约为 300 秒，Worker 连续 240 秒未成功续租会停止本地执行。
  租约过期后任务标记为 `LOST`，默认等待人工恢复。设置 `on_worker_lost = "retry"` 可自动重派。
- **六种同步方式**：rsync（参数与 tunasync 一致）、two-stage-rsync（tunasync 两遍同步：
  stage1 子集先发布 + stage2 全量）、script / git（worker 上始终在 `synora-scripts` 容器里跑，`SYNORA_*` 环境变量）、
  docker 和 HTTP 目录镜像。单份 HTTP 目录索引上限为 64 MiB，超过限制将判定失败并停止本轮清理。
- **删除/缩小保护**：`max_delete_files` / `max_delete_ratio` / `max_size_drop_ratio`
  同步前后校验，异常直接判失败
- **存储**：普通目录 / ZFS（dataset 创建参数由配置指定）/ Btrfs；快照 + 保留策略
  （默认关闭，逐 job 开启）；剩余空间保护
- **代理与出口**：http / socks5h / command / direct；延迟 + 出口 IP 探测；
  默认 Cloudflare 出口；镜像同步默认本机直连，可指定 ipv4/ipv6 与 bind 地址
- **cgroup v2 资源限制**（memory.max / cpu.max）与 Docker 资源限制
- **热重载** 支持 SIGHUP、`synora reload` 和 API。仅应用新增、变更及移除的任务，保留未变更任务的调度时间，重载不触发补跑。
- **运行记录** Manager 和单机守护进程在启动时及每小时检查一次。已结束记录默认从结束时算起保留 180 天，过期记录及其数据库日志副本和关联事件分批清理。排队、执行中和等待重试的任务不受影响。磁盘日志和快照仍按各自策略保留。若要永久保留，请在升级前在 `[daemon]` 下设置 `run_retention_days = 0`。修改后需重启 Manager 或单机守护进程。
- **TUI 控制台** 运行 `synora tui`，按 `?` 查看键位。按 `f` 查异常，`a` 看运行中，`p` 看排队，`/` 搜索，`Enter` 查看运行记录，`l` 跟踪最新日志。在运行记录中用左右方向键翻页，按 `/` 输入 UTC 日期（`YYYY-MM-DD`）可定位到当天及更早的记录，按 `Home` 回到最新一页。Worker 和代理均有独立列表。本机管理员可编辑任务和配置文件。
- **REST API**：Bearer token + RBAC；明文或 TLS/mTLS（tunasync 模式：manager 可选
  `ssl_cert/ssl_key`，worker 配 `ca_cert`）
- **监控**：Prometheus 指标 + Grafana 面板（任务状态/成功与否/失败/重试/耗时/带宽/
  传输量/仓库大小/下次运行/Worker 状态与负载/CPU/内存）
- **迁移工具**：`tunasync2synora.py`（tunasync workers.conf）、`yuki2synora.py`
  （Yuki repo YAML）一键迁移
- **tunasync.json 兼容**：状态 JSON 与 mirror-web 前端直接对接

## 快速开始

```sh
# 校验配置（报错带 文件:行号）
synora check -c /etc/synora/synora.toml

# 单机模式：调度器 + 执行器 + 指标端点一体
synora start -c /etc/synora/synora.toml

# 分布式模式（生产推荐）
synora-manager -c /etc/synora/synora.toml     # 本机 manager
synora-worker  -c /etc/synora/worker.toml     # 每台机器一个 worker

# 操作
synora tui -c /etc/synora/synora.toml         # 控制台
synora run <job> / synora run-group <group>   # 手动触发（实时开始，不排队）
synora stop <job> / synora reload             # 取消 / 热重载
synora status / synora logs <job>             # 状态 / 日志
synora snapshot list|rollback <job> ...       # 快照
synora worker list --manager URL --token T    # worker 管理
```

systemd（`deploy/systemd/`）：`synora-manager.service` 与 `synora-worker.service`，
装到 `/etc/systemd/system/` 后 `systemctl enable --now synora-manager`。

## 配置

逐项解析见 [docs/config-reference.md](docs/config-reference.md)；生产示例见
[examples/production.toml](examples/production.toml)；日常操作（注册 CF One /
WARP、添加代理、TUI 键位、命令对照、systemd 部署、与 tunasync 并行）见
[docs/operations.md](docs/operations.md)。

## 指标（Prometheus）

`synora_job_status`（0–12，12 表示完成但有告警）、`synora_job_runs_total`、
`synora_job_failures_total`、`synora_job_retries_total`、
`synora_job_bytes_transferred_total`、`synora_job_duration_seconds`、
`synora_job_memory_bytes`、`synora_job_cpu_seconds`、
`synora_job_cpu_percent`、`synora_job_cpu_usage_seconds_total`、
`synora_repository_size_bytes`、`synora_job_next_run_timestamp`、
`synora_worker_status`（0 离线/1 在线/2 停接/3 维护）、`synora_worker_jobs_running`。

任务内存、当前 CPU、CPU 百分比和带宽是运行期指标，任务结束后会从当前
Prometheus exposition 中删除；`synora_job_cpu_usage_seconds_total` 是累计
counter，用于保留历史 CPU 消耗，不会在任务结束时删除。

Grafana 面板模板：`deploy/grafana-synora.json`（导入后选择 Prometheus 数据源）。

## REST API

所有端点位于 `/api/v1`，`Authorization: Bearer <token>`；角色 admin / operator /
viewer，权限键 `jobs.read` / `jobs.spec.read` / `jobs.write` / `jobs.delete` / `runs.manage` / `workers.read` /
`workers.write` / `logs.read`。

| 方法 | 路径 | 用途 |
|---|---|---|
| POST | `/workers/register` | worker 注册（可带 `name`） |
| GET | `/jobs/{name}/spec` | 读取含环境变量和命令的完整配置，需要 `jobs.spec.read`，默认仅 admin 可用 |
| POST | `/workers/{id}/heartbeat` | 心跳 + 续租 + 领任务 |
| POST | `/runs/{id}/claim` | 原子认领（`?worker=`） |
| POST | `/runs/{id}/complete` | 回写结果 |
| POST | `/workers/{id}/retire`（兼容 `/drain`） / DELETE `/workers/{id}` | 停接新任务 / 注销 |
| GET | `/jobs` | 任务列表 |
| DELETE | `/jobs/{name}` | 删除任务配置、历史和日志，需要 `jobs.delete`，默认仅 admin 可用 |
| POST | `/jobs/{name}/run` / `/jobs/{name}/stop` | 触发 / 取消 |
| GET | `/jobs/{name}/history` / `/jobs/{name}/logs?tail=` | 历史 / 日志 |
| GET | `/workers` / `/proxies` | worker / 代理（延迟+出口 IP） |
| POST | `/reload` | 热重载 |
| GET | `/metrics` | Prometheus 指标，默认要求 `metrics.read` |

`/healthz` 和两个状态 JSON 默认允许匿名访问。可将 `synora_json_path` 或
`tunasync_json_path` 设为空字符串来关闭相应的状态接口。Prometheus 默认需携带
有 `metrics.read` 权限的 Bearer 令牌。仅在已限制抓取来源的可信网络中考虑
设置 `[api]` 下的 `metrics_auth = false`。

## 构建与开发

```sh
scripts/ci.sh  # 格式、版本、Clippy、测试和构建
```

Rust 版本固定在 `rust-toolchain.toml`。本地设置 `SYNORA_TEST_PG_URL` 指向空的、可丢弃的 PostgreSQL 数据库即可执行并发集成测试；CI 默认使用 PostgreSQL 17 执行该测试。

GitHub Actions：所有分支 push/PR 自动 CI；`VERSION` 文件变更时自动构建 Linux
x86_64/aarch64 并发布 Release。

## 工程加固与状态

代理、HTTP、快照、Manager/Worker 和 TUI 已实现；真实存储回滚及跨宿主共享存储接管仍需部署验收，HA 多 Manager 与通用 Provider SDK 未标记生产可用。

新版默认 rsync 23 判失败、快照失败阻止同步、metrics 要求认证、reload 要求 config.reload；Manager/Worker 租约协议需一起升级。
