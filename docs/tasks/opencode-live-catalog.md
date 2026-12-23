# 任务：插件注册期拉取 opencode 模型目录并 declare（opencode-live-catalog）

状态：已实施（2026-12-18）

## 目标

把 `opencode.ai` 的模型目录接入 rpi：插件在**注册期**（`register()`）向 opencode 的模型列表 API 拉取
可用模型，转换成 rpi 的模型声明（`api.declare`），与现有的 provider 包装一起生效。
用户不必再在 `~/.rpi/agent/models.json` 里手写 opencode-go 的模型列表；`rpi --list-models` /
`/model` 能直接看到当前可用模型、上下文上限与价格。

数据源（opencode 官方文档 + 本机实测）：

| 端点 | 用途 | 实测（匿名） |
| --- | --- | --- |
| `GET https://opencode.ai/inference/go/v1/models` | Go 套餐模型 | 200，37 条（chat 30 / decision / embedding） |
| `GET https://opencode.ai/inference/v1/models` | Console 公开模型 | 200，132 条（chat 85，其中 10 条免费） |
| `GET https://opencode.ai/console/api/v1/models` | 账号级全量（含自建 connection） | 需 key，**本任务不使用** |

响应是 OpenAI list 形状，`data[]` 每条含 `id` / `name` / `type` / `limit.{context,output}` /
`cost.text.*`（美元/百万 token）/ `capabilities.reasoning.supported` / `modalities.input` /
`api.<protocol>.base_url`；Go 列表另有 `go.{monthly_usage,training,zdr,limited_regions}`。
带 `Authorization: Bearer <key>` 时只返回该 key 工作区可用的模型。

## 设计决定（默认值，确认时可改）

1. **挂在哪**：在 `provider` feature 内新增子模块（建议 `src/features/provider/catalog.rs`），
   对 `discover_opencode_providers()` 找到的每个 provider，注册实现之后调用 `api.declare`。
   `FEATURES` 顺序不变（仍只有 provider / msys2-bash / go-usage 三项）。
2. **开关**：新增 `opencodeExtras.catalog`（bool，缺省 `true`）；`provider=false` 时 catalog 也不生效。
   字段类型不对按现有规则回落默认值并打印 warning。
3. **端点选择**（只看刚注册的 provider 的 baseUrl）：
   - 路径含 `/go/`（如 `https://opencode.ai/inference/go/openai/v1`）→ Go 列表；
   - 其他 opencode.ai 地址 → Console 公开列表；
   - 只声明 `type == "chat"` 的模型；Console 列表额外剔除全零价格（免费）模型
     （opencode 文档：免费模型只允许 OpenCode 客户端调用）。
4. **凭据**：`models.json` 里该 provider 有 `apiKey` 就带 `Authorization: Bearer`（取工作区可用子集），
   没有就匿名请求公开列表。key 只发往 opencode.ai，不写日志、不写缓存、不进 manifest。
5. **超时与降级**：单次请求总超时 1.5–2s；先看缓存：年龄 < 1 天 → 直接命中缓存、
   **不发网络请求**（启动提速）；否则拉取，失败/超时 → 回落磁盘缓存
   `<agent_dir>/cache/opencode-catalog.json`（键为端点 URL，含 `fetchedAt`，原子写）；
   连缓存也没有（或无网络且无缓存）→ 不 declare，只打印一行
   `rpi-opencode-extras: opencode catalog: <原因>`，**绝不中止插件注册**，其它 feature 照常工作。
   陈旧缓存仍可用（陈旧但可用的列表优于没有），日志里带缓存年龄。
6. **模型映射**（`data[]` → 完整 `rpi_ai::Model` JSON）：
   - `id`、`name`（`name` 缺失回落 `id`）
   - `api` = `"openai-completions"`，`provider` = provider id，`baseUrl` = `models.json` 里该 provider 的 baseUrl
   - `contextWindow` = `limit.context`，`maxTokens` = `limit.output`
   - `reasoning` = `capabilities.reasoning.supported`
   - `input` = 含 `image/*` → `["text","image"]`，否则 `["text"]`
   - `cost` = `{input: cost.text.input.price, output: cost.text.output.price, cacheRead: cost.text.input.cache.read, cacheWrite: cost.text.input.cache.write}`（缺失按 0），`costConfigured=true`
   - `tiers` / `cost.multipliers` / `thinkingLevelMap` 不映射（只取基础价与 reasoning 布尔）
   - 结果按 `id` 排序，保证每次声明稳定；过滤后为空则不 declare
7. **manifest 形状**（宿主 `ProviderManifest`，`deny_unknown_fields`）：
   `{"providers":[{"id": "<provider id>", "models": [<完整 Model 对象>...]}]}`；
   `requiresAuth` 用默认 `true`，不写 `apiKeyEnv`。
8. **覆盖关系**：`~/.rpi/agent/models.json` 中同 `(provider, api, id)` 的条目仍然覆盖插件声明
   （宿主既有规则）。用户当前 models.json 里 3 个 opencode-go 模型会覆盖同名声明，其余模型来自声明。
9. **刷新时机**：仍是加载期快照；更新要 `/reload` 或重启（与现有宿主行为一致，非目标里写明）。

## 验收标准

- [x] A1 新增 `src/features/provider/catalog.rs`（或等价模块）：URL 分类、响应解析/过滤/映射、缓存读写、
      声明 JSON 构造均为可单测的纯函数；HTTP 调用边界可注入（单测不打网络）。
- [x] A2 `provider::register` 在注册每个 opencode.ai provider 成功后调用 `declare`；
      `declare` 返回非 0 只打印 warning，不返回非 0、不中止后续注册。
- [x] A3 开关 `opencodeExtras.catalog`：缺省 `true`；`false` 时不发任何网络请求、不 declare；
      `provider=false` 时同样不生效；类型错误回落默认值 + warning。
- [x] A4 超时/断网/非 200/非法 JSON/无 `data` 数组时：按设计 5 降级（缓存 → 静默不声明），
      整个插件注册仍返回 0；`cargo test` 全程不联网（用注入的 fetch stub 覆盖这些分支）。
- [x] A5 实测 `rpi --list-models`（本机联网）能看到 opencode-go 的 Go chat 模型及其
      context/maxTokens/cost；models.json 里现有的 3 个模型仍以 models.json 的定义为准；
      `rpi --offline` 或断网模拟时启动不报错、不超时过久（≤2s）。
      实测注记：匿名列表 30 条 chat，但本机 models.json 里 opencode-go 带 key、走工作区子集，
      实际观测 13 条（与缓存文件一致）；覆盖关系用 usage cost 反推证实（0.3/1.2 来自 models.json）；
      断网/超时分支由 stub 单测覆盖，实机用 401 走通「失败→回落缓存」与「无缓存→不声明」。
- [x] A6 单元测试覆盖：Go/Console URL 分类；免费模型剔除；非 chat 过滤；字段映射（含缺失字段回落、
      image 模态判定、cost 缺失为 0）；按 id 排序；manifest JSON 形状（`deny_unknown_fields` 可反序列化）；
      缓存原子写/损坏回落/键隔离；开关默认值与回落。
- [x] A7 `cargo fmt --check`、`cargo clippy --locked --all-targets --no-deps -- -D warnings`、
      `cargo build --release`、`cargo test` 全过，0 warning。
- [x] A8 README 更新：能力表/provider 章节补充 catalog 行为、缓存路径、开关、刷新方式（`/reload`）、
      降级策略、已知限制；单测数量同步。
- [x] A9 无越界改动：`go_usage`、`msys2_shell`、header 注入逻辑、`docs/tasks/` 历史文档、`.github/` 不动。

## 边界

- 只改 `rpi-opencode-extras` 插件仓；不碰 `pi-rust`。
- 不写 `models.json` / `settings.json`；不引入新的第三方依赖（用现有 `ureq` + `serde_json`）。
- 不新增工具、命令、事件订阅；不修改 `FEATURES` 顺序；不恢复已删除的 notify / deepseek-search。
- 不使用 `#[allow(...)]` 压制告警。

## 非目标

- 不做运行时（每次请求）刷新、不做后台轮询；不做 `/reload` 之外的热更新。
- 不实现 OAuth / 账号登录；不调 `/console/api/v1/models`（需要 Console 权限的账号级接口）。
- 不声明 Anthropic Messages / Responses / 图片 / 视频 / embedding 等非 chat 模型，
  也不支持 baseUrl 路径既非 `/go/` 又非 Console 的其它 opencode 端点。
- 不映射 `cost.multipliers`、`cost.tiers`、`thinkingLevelMap`、`compat`。

## 风险

- 注册期同步网络请求：离线机器最坏多等一次超时（1.5–2s，有缓存后仅首次）。
  与宿主「目录发现应离线完成」的规范存在张力，靠短超时 + 磁盘缓存 + 静默降级缓解。
- opencode 模型列表字段是 models.dev v2，可能增减字段；解析按可选字段容错，缺失不 panic。
- 免费模型/工作区差异：匿名列表含免费模型（已剔除）；带 key 时以接口返回为准。
