# rpi-opencode-extras

rpi 原生 Rust `cdylib` 插件：给指向 opencode.ai 的 provider 注入请求头并声明实时模型目录、可选的 MSYS2 bash 后端、Go 套餐用量页脚。

| 能力 | 作用 | 开关（`opencodeExtras.*`） | 默认 |
| --- | --- | --- | --- |
| **`provider`** | 给 baseUrl 指向 opencode.ai 的 provider 注入请求头，并在注册期声明实时模型目录（`catalog`） | `provider`（目录另受 `catalog` 控制） | **开** |
| **`msys2-bash`** | 用 MSYS2 的 `bash` 覆盖内置 bash，并提供 3 个长命令管理工具（仅 Windows） | `bash` 段（段存在才启用） | 关 |
| **`go-usage`** | 在 TUI 页脚显示 opencode.ai Go 套餐用量与月度到期倒计时 | `goUsage` | **开** |

- 宿主：rpi `0.22.1+`（插件 ABI `4`）；产物：单个 `rpi_opencode_extras.dll` / `librpi_opencode_extras.so` / `librpi_opencode_extras.dylib`，单个 `export_plugin!` 入口
- 平台：Windows x64、Linux x64（glibc）、macOS（Intel / Apple Silicon）
- 不引入 `tokio` / `reqwest`（运行时与 provider HTTP 客户端由宿主提供；`ureq` 仅用于模型目录与用量拉取）
- **v0.2.3**：发布 CI 的 `aarch64-apple-darwin` 改在 `macos-15-intel` 上交叉编译（`macos-latest` arm64 runner 排队 15 分钟被 cancelled，导致 0.2.1/0.2.2 发布跳过 publish）
- **v0.2.2**：目录缓存移到 `<agent_dir>/cache/opencode-catalog.json`（旧地址 `.cache` 不再使用），并加 1 天 TTL：年龄 < 24h 直接命中缓存、不发网络请求（启动提速）；超时后拉取失败仍回落陈旧缓存
- **v0.2.1**：`msys2-bash` 命令输出按行自动识别 UTF-8 / GBK（GBK→UTF-8 解码），中文 Windows 命令不再乱码；截断点按 UTF-8/GBK 字符边界对齐
- **v0.2.0**：新增实时模型目录（`catalog`）；移除 `notify`（桌面通知）与 `deepseek-search`（网页检索）两项能力

## 安装

```bash
rpi install rpi-opencode-extras --github nsfoxer/rpi-opencode-extras   # 从 Release 安装
rpi extension update rpi-opencode-extras                               # 升级
rpi uninstall rpi-opencode-extras                                      # 卸载
```

预编译目标：`x86_64-pc-windows-msvc`、`x86_64-unknown-linux-gnu`（glibc）、`x86_64-apple-darwin`、`aarch64-apple-darwin`。宿主按精确三元组匹配；**不提供 Linux musl**（静态 musl 无法产出/加载 cdylib）。

源码构建：

```bash
cargo build --release
cp target/release/rpi_opencode_extras.dll ~/.rpi/agent/extensions/   # 先退出 rpi，否则 DLL 被占用
```

确认加载：

```bash
RPI_STARTUP_DIAGNOSTICS=1 rpi --verbose -p "1" 2>&1 | grep 'extensions: loaded'
```

工具数：未启用 `msys2-bash` 时插件贡献 0 个工具；启用后 4 个（`bash`、`get_cmd_result`、`kill_cmd`、`list_cmds`）。

## 配置

全部开关在 rpi 全局 `~/.rpi/agent/settings.json` 的 `opencodeExtras` 段（可用 `RPI_CODING_AGENT_DIR` 重定位），只读全局、不读项目级：

```jsonc
{
  "opencodeExtras": {
    "provider": true,
    "catalog": true,
    "goUsage": true,
    "bash": { "enabled": true, "kind": "msys2", "root": "C:\\msys64" }
  }
}
```

- 段或字段缺失 ⇒ 默认开启（`bash` 段例外：段存在才启用）；显式 `false` ⇒ 不注册该能力。
- 字段类型不对 ⇒ 打印一行 warning 并回落默认值，不影响加载。
- 配置只在插件加载时读一次，改完需重启 `rpi` 或 `/reload`。
- 历史兼容：`msys2Bash` → `bash`、`msys2Root` → `root`、`shell` → `path`（新键优先）。

## 功能说明

### 1. provider：请求头注入

opencode.ai 端点要求 `x-opencode-session`，缺失返回 `400 MissingSessionID`。插件按 baseUrl 自动包装指向 `opencode.ai`（含 `*.opencode.ai` 子域）的 provider，每次请求注入：

| header | 值 |
| --- | --- |
| `x-opencode-session` | `ses_<宿主 session id>`；已带 `ses_` 不重复；无 session 时 `rpi-<pid>` |
| `user-agent` | `rpi-opencode-extras/0.1` |

- 只按 URL 判断，provider 名字不参与；已有 header 保留、名字小写化、同名只留一份。
- 同一会话（含 `--session` 恢复）header 稳定；不同会话不同。不碰非 opencode.ai 端点，也不写 `models.json`。
- 不要在 `models.json` 手写 `x-opencode-session`（会写死成全会话共用一个 id）。

典型 `models.json`（`apiKey` 必填；`models` 可只写要定制的模型，其余由实时目录补齐）：

```json
{
  "providers": {
    "opencode-go": {
      "api": "openai-completions",
      "baseUrl": "https://opencode.ai/inference/go/openai/v1",
      "apiKey": "your-key"
    }
  }
}
```

### 2. 实时模型目录（catalog）

注册期（provider 注册成功后）向 opencode 模型列表 API 拉一份目录，转成完整 rpi 模型后 `api.declare`；`--list-models` 与 `/model` 立即可见（`rpi --list-models` 会打印 `opencode catalog: declared N models for ...`）。

| provider 的 `baseUrl` | 端点 | 过滤 |
| --- | --- | --- |
| 路径含 `/go/` | `GET https://opencode.ai/inference/go/v1/models` | `type == "chat"` |
| 其他 opencode.ai | `GET https://opencode.ai/inference/v1/models` | `type == "chat"`，并剔除全零价格（免费）模型 |

- 字段映射：`limit.context` → context、`limit.output` → max-out、`capabilities.reasoning.supported` → thinking、`modalities.input` → input（含 image 为 text+image）、`cost.text.*` → cost（缺失按 0）；按 id 排序；非 chat 不声明；不映射 tiers/multipliers/thinkingLevelMap/compat。
- 开关 `opencodeExtras.catalog`（默认 `true`）：`false` 时不发请求、不声明；`provider=false` 时同样不生效。
- 凭据：`models.json` 该 provider 有 `apiKey` 就带 `Bearer`（只返回该工作区可用子集，例如 Go 匿名 30 个 chat、带 key 可能只有 13 个），否则匿名；key 不写日志/缓存/manifest。
- 超时 1.8s（单次请求总超时，注册期同步执行，慢 DNS 可能略超）；缓存 `<agent_dir>/cache/opencode-catalog.json`（按端点分键、只存列表 JSON、原子写）。
- 缓存 TTL 1 天：年龄 < 24h 时直接用缓存、**完全不发网络请求**（启动提速）；超过 24h 才重新拉取；拉取失败仍回落到陈旧缓存。
- 降级顺序：实时列表 → 磁盘缓存 → 不声明（只打一行 `rpi-opencode-extras: opencode catalog: <原因>`）；任何失败都不中止插件注册。
- 覆盖：`models.json` 同 `(provider, api, id)` 条目优先于声明（手写的 `cost` / `name` 会生效）。
- 刷新：注册期快照；线上列表变化要 `/reload` 或重启 `rpi` 才重新拉取。断网且无缓存时只保留 `models.json` 里的模型。

### 3. msys2-bash：MSYS2 命令执行（可选，仅 Windows）

在 `opencodeExtras.bash` 写段才启用：`bash` 覆盖内置工具，另加 3 个长命令管理工具。

| 工具 | 用途 | 参数 |
| --- | --- | --- |
| `bash` | 执行命令，最多等 `waitSeconds` 秒 | `command`（必填）、`waitSeconds`、`timeout`、`cwd` |
| `get_cmd_result` | 取回命令输出与状态 | `id`、`waitSeconds` |
| `kill_cmd` | 杀掉运行中的命令（整棵进程树） | `id` |
| `list_cmds` | 列出运行中 + 最近完成的命令 | 无 |

- `waitSeconds`（本次调用最多阻塞多久，1-120，到点返回 running + id）与 `timeout`（命令总截止，1-1800，到点杀树）不是一回事。
- 输出解码：按行判断——合法 UTF-8 原样保留，否则按 GBK（CP936）解码，失败再 UTF-8 lossy 兜底；UTF-8 与 GBK 混合输出也能正确解码；截断按字符边界对齐。`bash` 与 `get_cmd_result` 返回的文本走同一逻辑。
- 模型取消等待只停止阻塞、命令继续跑（可用 `get_cmd_result` 取回）；`kill_cmd` 才杀进程，且幂等。
- `kind` 选后端：`msys2`（默认，需 `root`，如 `C:\msys64`）、`git-bash`（需 `root`，如 `C:\Program Files\Git`）、`powershell` / `cmd`（无需 `root`）；`path` 可换 shell（如 `pwsh.exe`）。
- 默认非 login shell（`bash -c`）+ 启动期捕获一次环境变量（`envFrom`：`bash` 默认 / `fish` / `none`；`fish` 只继承 `set -xg` 导出变量，不含 fish 函数/别名），比 `-lc` 每条命令快约 600ms；缓存 `%APPDATA%\rpi\msys2-bash-env.json`。
- 配置字段：`kind`、`root`、`path`、`msystem`（默认 `MINGW64`）、`envFrom`、`loginShell`（默认 `false`）、`waitSeconds`（30）、`defaultTimeoutSeconds`（900）、`maxOutputBytes`（1 MiB）、`maxJobs`（20）、`security.blacklistEnabled`（true）、`security.blacklistPatterns`（内置：`rm -rf /`、`mkfs.*`、`dd ... of=/dev/`、`format X:`、`reg add|delete`、`shutdown`、`rd /s /q X:\`）。
- Windows 路径在 JSON 里写 `"C:\\msys64"` 或 `"C:/msys64"`；`git-bash` / `msys2` 在 `rpis` 沙箱内会 `0xC0000142`，沙箱里用 `powershell` / `cmd` 或 `rpis --no-sandbox`。
- 关闭：删掉 `bash` 段（或置 `"enabled": false`），内置 Git Bash 恢复，无需卸载 DLL。

### 4. go-usage：Go 套餐用量（TUI 页脚）

`footer.after` 单行：`Go 5h 1% · 周 23% · 月 65% ⟳ 2d17h`（5h / 周 / 月已用百分比 + 月度到期倒计时；缺失窗口跳过，不显示 0%）。

- 仅交互式 TUI 且当前 provider 指向 opencode.ai 时显示；切走 provider 即隐藏，切回恢复。
- 事件驱动（`BeforeTuiStart` 首次、`AgentStart`、`AgentSettled`、`ModelSelect`），两次成功拉取至少隔 60s；失败保留上次内容。
- 凭据只读 `models.json` 里 opencode.ai provider 的 `apiKey`（不读环境变量）；错误与日志不含 key。
- 端点 `GET https://opencode.ai/inference/go/v1/usage`（`zen/go/v1/usage` 兜底）。

## 故障排查

| 现象 | 处理 |
| --- | --- |
| `400 MissingSessionID` | 确认 `models.json` 的 baseUrl 是 `opencode.ai` 或 `*.opencode.ai` |
| `opencode-go` 只有 models.json 里的少数模型 | 看启动输出 `opencode catalog:` 行；确认 `catalog` / `provider` 为 true、能联网（或已有缓存） |
| 改了线上模型列表没生效 | 注册期快照：`/reload` 或重启 `rpi` |
| `--list-models` 少了模型 | 非 chat / Console 免费模型不声明；被宿主拒绝会有 `host rejected declared catalog` |
| `cp` 报 `Device or resource busy` | 退出 rpi，或先把旧 DLL 改名再复制 |
| 工具数不是 4 | 检查 `opencodeExtras.bash` 段是否存在、`enabled`，看 `msys2-bash disabled:` 日志 |
| `root is required` / `root is not a directory` | 补 `root`；路径必须存在且反斜杠写成 `\\` |
| `invalid escape at line N column M` / `invalid JSON` | JSON 反斜杠转义问题，改用 `\\` 或 `/` |
| `envVars=0` + `env capture skipped` | 环境捕获失败：检查 `envFrom` 指定的 shell；命令仍可用 |
| fish 变量 / 函数没继承 | 只有 `set -xg` 导出变量会被继承 |
| 长命令 30 秒就被杀 | 调大 `timeout`（不是 `waitSeconds`） |
| `get_cmd_result` 报 `no such job` | 每次 `rpi -p` 是新进程；同一会话内多轮调用才有效 |

## 开发向

- 入口：`export_plugin!` → `registry::register_all` → 按 `features::FEATURES` 顺序注册（provider → msys2-bash[仅 windows] → go-usage）；任一返回非 0 即中止上报。
- 共享核心：`config.rs`（agent 目录 / models.json / provider 筛选）、`headers.rs`、`error.rs`；各能力在 `src/features/<name>/`（`provider/{mod,factory,header_provider,error_provider,catalog,live_check}.rs`、`msys2_shell/…`、`go_usage/…`）。
- 新增 feature：写 `src/features/<name>.rs` 的 `register(api) -> i32`，在 `features/mod.rs` 声明并追加 `FEATURES`；不要新增第二个 `export_plugin!`。
- 事件回调只做内存读写 / 起线程；宿主调用（`GetExecutionContext`、UiComponent、runtime_action）都在工作线程执行；`BeforeTuiStart` 是唯一 TUI 门控。
- 构建校验：

```bash
cargo fmt --check && cargo clippy --locked --all-targets --no-deps -- -D warnings
cargo build --release && cargo test     # 162 passed + 2 ignored（联网 live_check）
```

- 已知限制：配置 / 目录都是加载期快照；`get_cmd_result` 状态是进程内；`poll` 同步阻塞最多 `waitSeconds`；msys2-bash 仅 Windows；不映射价格 tiers / multipliers；`models.json` 未知键保留依赖宿主行为。
- 发布：`Cargo.toml` 与 `rpi-extension.json` 的版本必须一致；打 tag `rpi-opencode-extras-v<version>` 推到 github 触发 `release.yml`（checks → 4 平台构建 → 发布归档与 `rpi-extension.json` 清单）。
