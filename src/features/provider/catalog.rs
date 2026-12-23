//! opencode 模型目录：注册期拉取 → 映射成 rpi 模型 → `api.declare`。
//!
//! 用户不必再在 `models.json` 里手写 opencode 的模型列表：只要某个 provider 的
//! `baseUrl` 指向 opencode.ai，插件就在**注册实现之后**向宿主声明一份实时目录
//! （Go 套餐列表或 Console 公开列表，取决于 `baseUrl` 路径）。
//!
//! 约束（与 PRD 一一对应）：
//! - 只声明 `type == "chat"` 的模型；Console 列表额外剔除全零价格（免费）模型。
//! - 单次请求总超时 [`REQUEST_TIMEOUT`]；失败/超时/非法响应 → 回落磁盘缓存
//!   `<agent_dir>/cache/opencode-catalog.json`（按端点 URL 分键，原子写）；
//!   连缓存也没有就不声明，只打印一行 `rpi-opencode-extras: opencode catalog: <原因>`。
//! - 绝不中止插件注册；凭据（`models.json` 里该 provider 的 `apiKey`）只进请求头，
//!   不进日志、不进缓存、不进 manifest。
//! - 缓存新鲜度：年龄 < [`CACHE_TTL`]（1 天）时直接命中缓存、**不发网络请求**
//!   （加快启动）；超过 TTL 才重新拉取；拉取失败时回落到陈旧缓存（陈旧但可用的
//!   列表优于没有）。日志里始终带缓存年龄。
//!
//! 分层：URL 分类、响应解析/过滤/映射、缓存读写、manifest 构造都是纯函数；
//! HTTP 与时钟通过 [`CatalogRequest`] / [`FetchFn`] 注入，单测全程不联网。

use crate::config::ProviderSpec;
use crate::settings::FeatureToggles;
use rpi_ai::{Api, InputModality, Model, ModelCost, ModelCostRates};
use rpi_plugin_sdk::{PluginApi, StbStringRef};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 所有 catalog 诊断行的统一前缀（单行、不含 key）。
pub const LOG_PREFIX: &str = "rpi-opencode-extras: opencode catalog: ";

/// Go 套餐模型列表端点（匿名可读；带 key 时返回该工作区可用子集）。
pub const GO_MODELS_ENDPOINT: &str = "https://opencode.ai/inference/go/v1/models";

/// Console 公开模型列表端点（匿名可读；带 key 时返回该工作区可用子集）。
pub const CONSOLE_MODELS_ENDPOINT: &str = "https://opencode.ai/inference/v1/models";

/// 缓存文件名（位于 `<agent_dir>/cache/` 下）。
const CACHE_FILE_NAME: &str = "opencode-catalog.json";

/// 缓存有效期（秒）：年龄小于该值时直接命中缓存、不发网络请求。
/// 1 天：模型目录变动低频，启动速度优先；过期后拉取失败仍回落到陈旧缓存。
const CACHE_TTL_SECS: u64 = 24 * 60 * 60;

/// 缓存格式版本号（仅用于人工排查与将来演进）。
const CACHE_VERSION: u64 = 1;

/// 单次请求总超时。注册期同步请求，必须短：离线机器最坏只多等这一下（≤2s）。
pub const REQUEST_TIMEOUT: Duration = Duration::from_millis(1800);

/// 响应体读取上限，防止异常响应打爆内存（真实响应约 50–170KB）。
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

// ===========================================================================
// 开关与端点
// ===========================================================================

/// 判断 catalog 是否应当执行。
///
/// 参数：`toggles` 为 `settings.json` 的 `opencodeExtras` 开关。
/// 返回：`provider` 与 `catalog` 同时为 `true` 时才执行；`provider=false` 时
/// 整个 provider feature 已提前返回，这里再兜一层，保证不发网络请求也不 declare。
pub fn enabled(toggles: &FeatureToggles) -> bool {
    toggles.provider && toggles.catalog
}

/// 模型列表的来源，决定请求哪个端点以及是否剔除免费模型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSource {
    /// Go 套餐列表：`/go/` 端点。
    Go,
    /// Console 公开列表：其余 opencode.ai 端点。
    Console,
}

impl CatalogSource {
    /// 该来源对应的模型列表 URL。
    ///
    /// 返回：固定常量 [`GO_MODELS_ENDPOINT`] 或 [`CONSOLE_MODELS_ENDPOINT`]。
    pub fn endpoint(self) -> &'static str {
        match self {
            CatalogSource::Go => GO_MODELS_ENDPOINT,
            CatalogSource::Console => CONSOLE_MODELS_ENDPOINT,
        }
    }

    /// 是否剔除全零价格（免费）模型。
    ///
    /// 返回：只有 Console 公开列表需要剔除（opencode 文档：免费模型只允许
    /// OpenCode 客户端调用）；Go 列表原样保留。
    pub fn drops_free_models(self) -> bool {
        matches!(self, CatalogSource::Console)
    }
}

/// 按 provider 的 `baseUrl` 分类出模型列表来源。
///
/// 参数：`base_url` 为 `models.json` 里该 provider 的 `baseUrl`。
/// 返回：`baseUrl` 指向 opencode.ai 且路径含 `/go/` 段 → [`CatalogSource::Go`]；
/// 其他 opencode.ai 地址 → [`CatalogSource::Console`]；非 opencode.ai 或无法解析 → `None`
/// （PRD 非目标：不支持其它端点）。
pub fn endpoint_for(base_url: &str) -> Option<CatalogSource> {
    // 第一步：只接受 opencode.ai（与 header 注入共用同一套域名判定）。
    if !crate::headers::is_opencode_ai_url(base_url) {
        return None;
    }
    let parsed = url::Url::parse(base_url).ok()?;
    // 第二步：路径含独立的 `go` 段（如 /inference/go/openai/v1）→ Go 列表。
    let is_go = parsed.path().split('/').any(|segment| segment == "go");
    Some(if is_go {
        CatalogSource::Go
    } else {
        CatalogSource::Console
    })
}

// ===========================================================================
// 响应解析 / 过滤 / 映射（纯函数）
// ===========================================================================

/// 解析模型列表响应正文，返回原始 `data[]` 条目。
///
/// 参数：`body` 为模型列表端点返回的 JSON 文本。
/// 返回：`Ok(原始条目数组)`（可能为空）；非法 JSON 或缺少 `data` 数组时 `Err(原因)`。
/// 错误文本不含任何凭据（响应体里本来也没有）。
pub fn parse_list(body: &str) -> Result<Vec<Value>, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|error| format!("invalid JSON ({error})"))?;
    match root.get("data").and_then(Value::as_array) {
        Some(items) => Ok(items.clone()),
        None => Err("response has no `data` array".to_string()),
    }
}

/// 把模型列表条目映射成完整的 `rpi_ai::Model` JSON 数组。
///
/// 参数：
/// - `entries`：响应里的原始 `data[]` 条目（或缓存里的同名数组）。
/// - `provider_id`：`models.json` 里的 provider key，写进每个模型的 `provider`。
/// - `base_url`：`models.json` 里该 provider 的 `baseUrl`，写进每个模型的 `baseUrl`。
/// - `source`：列表来源（决定是否剔除免费模型）。
///
/// 返回：按 `id` 升序排列的模型 JSON 数组（同 `id` 保留先出现的一条）。
/// 只保留 `type == "chat"` 且有非空 `id` 的条目；字段缺失按契约回落：
/// `name` → `id`，`limit.*` → 0，`reasoning` → false，`cost.*` 缺失 → 0，
/// `modalities.input` 不含 `image/*` → `["text"]`。
pub fn build_models(
    entries: &[Value],
    provider_id: &str,
    base_url: &str,
    source: CatalogSource,
) -> Vec<Value> {
    // BTreeMap 同时完成按 id 排序与去重，保证每次声明的顺序与内容都稳定。
    let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
    for entry in entries {
        if let Some((id, model)) = map_entry(entry, provider_id, base_url, source) {
            by_id.entry(id).or_insert(model);
        }
    }
    by_id.into_values().collect()
}

/// 把单条列表条目映射成 `(id, 完整模型 JSON)`。
///
/// 参数：`entry` 原始条目；其余同 [`build_models`]。
/// 返回：非 chat、缺 id 或被免费过滤剔除时 `None`。
fn map_entry(
    entry: &Value,
    provider_id: &str,
    base_url: &str,
    source: CatalogSource,
) -> Option<(String, Value)> {
    // 第一步：只保留 type == "chat" 且 id 非空的条目（decision / embedding 等一律跳过）。
    if entry.get("type").and_then(Value::as_str) != Some("chat") {
        return None;
    }
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_string();

    // 第二步：读取基础价（缺失按 0，见 PRD 设计 6）。
    let input_price = number_at(entry, &["cost", "text", "input", "price"]).unwrap_or(0.0);
    let output_price = number_at(entry, &["cost", "text", "output", "price"]).unwrap_or(0.0);

    // 第三步：Console 列表剔除全零价格（免费）模型；缺失价格按 0 处理，同样视为免费。
    if source.drops_free_models() && input_price == 0.0 && output_price == 0.0 {
        return None;
    }

    // 第四步：读取其余字段，缺失一律回落。
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(&id)
        .to_string();
    let context_window = number_at(entry, &["limit", "context"]).map_or(0, to_count);
    let max_tokens = number_at(entry, &["limit", "output"]).map_or(0, to_count);
    let reasoning = entry
        .pointer("/capabilities/reasoning/supported")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_image = entry
        .pointer("/modalities/input")
        .and_then(Value::as_array)
        .is_some_and(|modalities| {
            modalities
                .iter()
                .filter_map(Value::as_str)
                .any(is_image_modality)
        });
    let input = if supports_image {
        vec![InputModality::Text, InputModality::Image]
    } else {
        vec![InputModality::Text]
    };

    // 第五步：用 rpi_ai 的类型构造完整模型，保证字段名与宿主解析完全一致。
    let cache_read = number_at(entry, &["cost", "text", "input", "cache", "read"]).unwrap_or(0.0);
    let cache_write = number_at(entry, &["cost", "text", "input", "cache", "write"]).unwrap_or(0.0);
    let model = Model {
        id: id.clone(),
        name,
        api: Api::OpenaiCompletions,
        provider: provider_id.to_string(),
        base_url: base_url.to_string(),
        reasoning,
        thinking_level_map: None,
        input,
        cost: ModelCost {
            rates: ModelCostRates {
                input: input_price,
                output: output_price,
                cache_read,
                cache_write,
            },
            tiers: Vec::new(),
        },
        cost_configured: true,
        context_window,
        max_tokens,
        sampling_params: None,
        headers: None,
        compat: None,
    };
    let value = serde_json::to_value(&model).ok()?;
    Some((id, value))
}

/// 按路径逐层读取一个有限数值；任一层缺失或不是数字时返回 `None`。
///
/// 参数：`value` 条目根；`path` 依次下钻的键名。
/// 返回：有限 `f64`，或 `None`。
fn number_at(value: &Value, path: &[&str]) -> Option<f64> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_f64().filter(|number| number.is_finite())
}

/// 把非负数值转成计数（token 上限 / 上下文窗口）。
///
/// 参数：`value` 已过滤有限的数值。
/// 返回：负数与 0 归 0；正数向下取整。
fn to_count(value: f64) -> u64 {
    if value <= 0.0 {
        0
    } else {
        value as u64
    }
}

/// 判断一个模态字符串是否代表图片输入。
///
/// 参数：`modality` 例如 `"text"`、`"image/png"`、`"image"`。
/// 返回：`"image"` 或以 `"image/"` 开头时为 `true`。
fn is_image_modality(modality: &str) -> bool {
    modality == "image" || modality.starts_with("image/")
}

/// 构造宿主 `ProviderManifest` 形状的声明 JSON。
///
/// 参数：`provider_id` 宿主 provider id；`models` 完整 `rpi_ai::Model` JSON 数组。
/// 返回：`{"providers":[{"id":"<id>","models":[...]}]}`。
/// `requiresAuth` 用宿主默认 `true`，不写 `apiKeyEnv`，不放任何其它键
/// （宿主 `ProviderManifest` 是 `deny_unknown_fields`）。
pub fn build_manifest(provider_id: &str, models: Vec<Value>) -> Value {
    json!({
        "providers": [{
            "id": provider_id,
            "models": models,
        }]
    })
}

// ===========================================================================
// 缓存（按端点 URL 分键，原子写）
// ===========================================================================

/// 一个端点命中的缓存内容。
#[derive(Debug, Clone, PartialEq)]
pub struct CachedList {
    /// 写入缓存时的 unix 秒时间戳。
    pub fetched_at: u64,
    /// 原始 `data[]` 条目（只存列表本身，不存凭据）。
    pub models: Vec<Value>,
}

/// 判断缓存年龄是否在有效期内。
///
/// 参数：`age_secs` 为当前时间与 `fetchedAt` 的差（秒）。
/// 返回：`age_secs < CACHE_TTL_SECS` 时为 `true`（直接命中缓存、不发网络请求）。
fn is_fresh(age_secs: u64) -> bool {
    age_secs < CACHE_TTL_SECS
}

/// 缓存文件的完整路径：`<agent_dir>/cache/opencode-catalog.json`。
///
/// 参数：`agent_dir` 全局 agent 目录。
/// 返回：缓存文件路径。
pub fn cache_file(agent_dir: &Path) -> PathBuf {
    agent_dir.join("cache").join(CACHE_FILE_NAME)
}

/// 读取指定端点的缓存。
///
/// 参数：`path` 缓存文件路径；`endpoint` 模型列表端点 URL。
/// 返回：命中时 `Some(条目)`；文件缺失、内容损坏、结构不符或没有该端点键时 `None`
/// （文件损坏一律当作无缓存；不同端点之间互不影响）。
pub fn read_cache(path: &Path, endpoint: &str) -> Option<CachedList> {
    // 第一步：读文件并解析为 JSON；任何失败都视为无缓存。
    let text = std::fs::read_to_string(path).ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;
    // 第二步：只取当前端点键，保证端点间隔离。
    let entry = root.get("endpoints")?.get(endpoint)?;
    let fetched_at = entry.get("fetchedAt")?.as_u64()?;
    let models = entry.get("models")?.as_array()?.clone();
    Some(CachedList { fetched_at, models })
}

/// 更新指定端点的缓存（保留其它端点键）。
///
/// 参数：`path` 缓存文件路径；`endpoint` 端点 URL；`fetched_at` 当前 unix 秒；
/// `models` 原始 `data[]` 条目。
/// 返回：写入成功 `Ok(())`；失败 `Err(原因)`（调用方转成诊断行，不中止声明）。
///
/// 写入方式：先写 `<file>.tmp` 再 rename，避免进程被杀时留下半写文件。
/// 旧缓存损坏时从空表开始，不保留损坏内容。
pub fn write_cache(
    path: &Path,
    endpoint: &str,
    fetched_at: u64,
    models: &[Value],
) -> Result<(), String> {
    // 第一步：读出其它端点的旧条目；损坏/缺失时当作空表。
    let mut endpoints: Map<String, Value> = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|root| root.get("endpoints").and_then(Value::as_object).cloned())
        .unwrap_or_default();
    // 第二步：只替换当前端点键（缓存里只有列表 JSON 与时间戳，没有任何凭据）。
    endpoints.insert(
        endpoint.to_string(),
        json!({
            "fetchedAt": fetched_at,
            "models": models,
        }),
    );
    let root = json!({
        "version": CACHE_VERSION,
        "endpoints": endpoints,
    });
    let text = serde_json::to_string_pretty(&root)
        .map_err(|error| format!("cannot encode catalog cache ({error})"))?;
    // 第三步：确保目录存在，然后先写 .tmp 再原子替换。
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create cache dir {} ({error})", parent.display()))?;
    }
    let tmp_path = tmp_path_for(path);
    std::fs::write(&tmp_path, text)
        .map_err(|error| format!("cannot write {} ({error})", tmp_path.display()))?;
    if let Err(error) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("cannot replace {} ({error})", path.display()));
    }
    Ok(())
}

/// 缓存临时文件路径：在原名后追加 `.tmp`。
///
/// 参数：`path` 最终缓存文件路径。
/// 返回：`<path>.tmp`。
fn tmp_path_for(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    PathBuf::from(name)
}

// ===========================================================================
// HTTP 拉取（可注入边界）
// ===========================================================================

/// HTTP 拉取边界：`(url, api_key, timeout) -> 响应正文`。
///
/// 生产实现是 [`http_fetch`]；单测注入 stub，保证 `cargo test` 全程不联网。
/// 约定：错误文本只含状态码/传输原因，**绝不含 key**；`api_key` 为 `None` 时
/// 请求不得携带 `Authorization` 头。
pub type FetchFn = dyn Fn(&str, Option<&str>, Duration) -> Result<String, String>;

/// 用 `ureq` 发起一次 GET。
///
/// 参数：
/// - `url`：模型列表端点。
/// - `api_key`：该 provider 的凭据；有值时带 `Authorization: Bearer <key>`，
///   只发往 opencode.ai，不进日志、不写缓存、不进 manifest。
/// - `timeout`：单次请求总超时（连接 + 读取）。
///
/// 返回：`Ok(响应正文)`；非 200、传输错误或正文超限时 `Err(原因)`。
pub fn http_fetch(url: &str, api_key: Option<&str>, timeout: Duration) -> Result<String, String> {
    let agent = ureq::AgentBuilder::new().timeout(timeout).build();
    let mut request = agent.get(url);
    // 无 key 时匿名请求：不要发送空的 Authorization 头。
    if let Some(key) = api_key {
        request = request.set("Authorization", &format!("Bearer {key}"));
    }
    match request.call() {
        Ok(response) => read_capped(response.into_reader()),
        // 错误文本只保留状态码，不回显响应体（避免把服务端信息带进日志）。
        Err(ureq::Error::Status(code, _response)) => Err(format!("HTTP {code}")),
        Err(ureq::Error::Transport(error)) => Err(format!("transport error ({error})")),
    }
}

/// 读取响应正文，超过上限直接报错（防止异常响应打爆内存）。
///
/// 参数：`reader` 响应正文读取器。
/// 返回：`Ok(UTF-8 lossy 正文)`；读取失败或超过 [`MAX_RESPONSE_BYTES`] 时 `Err(原因)`。
fn read_capped(reader: impl Read) -> Result<String, String> {
    let mut buffer = Vec::new();
    reader
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut buffer)
        .map_err(|error| format!("cannot read response body ({error})"))?;
    if buffer.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(format!("response body exceeds {MAX_RESPONSE_BYTES} bytes"));
    }
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

// ===========================================================================
// 编排（注入 fetch / 时钟 / 缓存路径）
// ===========================================================================

/// 一次声明准备所需的全部输入。
pub struct CatalogRequest<'a> {
    /// `models.json` 里的 provider key。
    pub provider_id: &'a str,
    /// `models.json` 里该 provider 的 `baseUrl`（既用于分类，也写进每个模型）。
    pub base_url: &'a str,
    /// 该 provider 的凭据（可为空 = 匿名请求）。
    pub api_key: Option<&'a str>,
    /// 缓存文件路径；`None` 表示拿不到 agent 目录（仍可拉取，只是不读写缓存）。
    pub cache_path: Option<&'a Path>,
    /// 当前 unix 秒时间戳（注入时钟，便于测试缓存年龄）。
    pub now_unix: u64,
}

/// 准备完成的声明：manifest + 需要打印的诊断行。
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedCatalog {
    /// 可直接交给 `api.declare` 的 manifest JSON。
    pub manifest: Value,
    /// 需要打印到 stderr 的单行诊断（不含 key）。
    pub logs: Vec<String>,
}

/// 拉取（或回落缓存）并构造一份 provider 声明。
///
/// 参数：
/// - `request`：provider 标识、凭据、缓存路径与当前时间。
/// - `fetch`：HTTP 拉取边界（生产为 [`http_fetch`]，测试为 stub）。
///
/// 返回：`Ok(PreparedCatalog)` 表示应当 declare；`Err(原因)` 表示本次不声明
/// （原因已包含端点/失败信息，调用方加前缀打印成一行）。
///
/// 流程：
/// 1. 按 `baseUrl` 分类端点；
/// 2. 缓存年龄 < [`CACHE_TTL_SECS`] → 直接命中缓存、不发网络请求（启动提速）；
/// 3. 否则拉取并解析 `data[]`；成功则映射、写缓存，过滤后为空则不声明；
/// 4. 拉取/解析失败则回落到陈旧磁盘缓存（日志带缓存年龄）；
/// 5. 缓存也没有 → 返回 `Err`（静默不声明，不影响插件注册）。
pub fn resolve(request: &CatalogRequest<'_>, fetch: &FetchFn) -> Result<PreparedCatalog, String> {
    // 第一步：分类端点。非 opencode.ai / 无法解析的 baseUrl 不支持。
    let source = endpoint_for(request.base_url)
        .ok_or_else(|| format!("unsupported baseUrl `{}`", request.base_url))?;
    let endpoint = source.endpoint();
    let mut logs = Vec::new();

    // 第二步：读一次缓存；新鲜（< TTL）且可用时直接声明，完全跳过网络请求。
    let cached = request
        .cache_path
        .and_then(|path| read_cache(path, endpoint));
    if let Some(list) = &cached {
        let age = request.now_unix.saturating_sub(list.fetched_at);
        if is_fresh(age) {
            let models = build_models(&list.models, request.provider_id, request.base_url, source);
            if !models.is_empty() {
                logs.push(format!(
                    "using fresh cache for `{}` ({age}s old, {} models); skipped fetch",
                    request.provider_id,
                    models.len()
                ));
                return Ok(PreparedCatalog {
                    manifest: build_manifest(request.provider_id, models),
                    logs,
                });
            }
        }
    }

    // 第三步：拉取 + 解析；两类失败共用同一条降级路径。
    let attempt = fetch(endpoint, request.api_key, REQUEST_TIMEOUT)
        .map_err(|error| format!("{endpoint} fetch failed ({error})"))
        .and_then(|body| {
            parse_list(&body).map_err(|error| format!("{endpoint} invalid response ({error})"))
        });

    let models = match attempt {
        Ok(entries) => {
            // 第四步（成功）：映射成完整模型；过滤后为空则不声明（也不污染缓存）。
            let models = build_models(&entries, request.provider_id, request.base_url, source);
            if models.is_empty() {
                return Err(format!("{endpoint} returned no usable chat models"));
            }
            // 第五步：尽力更新缓存；写缓存失败只记一行诊断，不影响本次声明。
            if let Some(path) = request.cache_path {
                if let Err(error) = write_cache(path, endpoint, request.now_unix, &entries) {
                    logs.push(format!("{error}; declaration continues"));
                }
            }
            logs.push(format!(
                "declared {} models for `{}` from {endpoint}",
                models.len(),
                request.provider_id
            ));
            models
        }
        Err(reason) => {
            // 第六步（降级）：回落磁盘缓存（含已过 TTL 的陈旧缓存），日志里带缓存年龄。
            let Some(list) = cached else {
                return Err(format!("{reason}; no cache"));
            };
            let models = build_models(&list.models, request.provider_id, request.base_url, source);
            if models.is_empty() {
                return Err(format!("{reason}; cached list unusable"));
            }
            let age = request.now_unix.saturating_sub(list.fetched_at);
            logs.push(format!(
                "{reason}; using cache for `{}` ({age}s old, {} models)",
                request.provider_id,
                models.len()
            ));
            models
        }
    };

    Ok(PreparedCatalog {
        manifest: build_manifest(request.provider_id, models),
        logs,
    })
}

// ===========================================================================
// 宿主对接
// ===========================================================================

/// 为一个已成功注册实现的 provider 声明实时模型目录。
///
/// 参数：
/// - `api`：宿主 API 表；`api.declare` 为 `None` 时直接返回（不发网络请求）。
/// - `spec`：`models.json` 里筛出的 opencode.ai provider。
/// - `api_key`：该 provider 的凭据（可为空 = 匿名请求公开列表）。
///
/// 行为：任何失败都只打印一行带 [`LOG_PREFIX`] 的诊断；`api.declare` 返回非 0
/// 也只打印 warning，不向调用方返回错误（不中止后续注册）。
pub fn declare(api: &PluginApi, spec: &ProviderSpec, api_key: Option<&str>) {
    // 宿主不支持 declare（旧宿主）→ 什么也不做，也不发网络请求。
    let Some(declare_fn) = api.declare else {
        return;
    };
    let cache_path = crate::settings::agent_dir().map(|dir| cache_file(&dir));
    let request = CatalogRequest {
        provider_id: &spec.id,
        base_url: &spec.base_url,
        api_key,
        cache_path: cache_path.as_deref(),
        now_unix: unix_now(),
    };
    match resolve(&request, &http_fetch) {
        Ok(prepared) => {
            for line in &prepared.logs {
                log(line);
            }
            let json = prepared.manifest.to_string();
            let rc = declare_fn(StbStringRef::from_str(&json));
            if rc != 0 {
                log(&format!(
                    "host rejected declared catalog for `{}` (rc={rc})",
                    spec.id
                ));
            }
        }
        Err(reason) => log(&reason),
    }
}

/// 打印一行 catalog 诊断到 stderr。
///
/// 参数：`line` 诊断内容（不含前缀、不含 key）。
/// 行为：换行符一律压成空格，保证输出始终是单行且以 [`LOG_PREFIX`] 开头。
pub fn log(line: &str) {
    eprintln!("{LOG_PREFIX}{}", single_line(line));
}

/// 把可能含换行的文本压成单行。
///
/// 参数：`text` 任意诊断文本。
/// 返回：`\r` / `\n` 替换为空格后的字符串。
fn single_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

/// 当前 unix 秒时间戳。
///
/// 返回：系统时间距 Unix 纪元（1970-01-01 UTC）的整秒数；系统时间早于纪元时为 0。
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

// ===========================================================================
// 单元测试（全部离线：HTTP 由 stub 注入）
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::FeatureToggles;

    /// 测试用临时目录（每个测试用不同 tag，结束后不强制清理）。
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rpi-opencode-extras-catalog-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir must be creatable");
        dir
    }

    /// 提取模型数组里的 id 列表。
    fn ids(models: &[Value]) -> Vec<&str> {
        models
            .iter()
            .filter_map(|model| model.get("id").and_then(Value::as_str))
            .collect()
    }

    /// 一条接近真实响应的 Go chat 条目。
    fn go_chat(id: &str) -> Value {
        json!({
            "id": id,
            "name": format!("Name {id}"),
            "type": "chat",
            "limit": {"context": 200000, "output": 32000},
            "capabilities": {"reasoning": {"supported": true}},
            "modalities": {"input": ["text", "image/png"]},
            "cost": {
                "text": {
                    "input": {"price": 0.15, "cache": {"read": 0.02, "write": 0.05}},
                    "output": {"price": 0.6}
                }
            },
            "api": {"chat-completions": {"base_url": "https://opencode.ai/inference/go/openai/v1"}},
            "go": {"monthly_usage": true, "training": false, "zdr": true, "limited_regions": []}
        })
    }

    /// 一条带 `data` 数组的最小响应。
    fn response_with(entries: Vec<Value>) -> String {
        json!({"object": "list", "data": entries}).to_string()
    }

    // --- URL 分类 -----------------------------------------------------------

    #[test]
    fn go_base_urls_map_to_the_go_endpoint() {
        assert_eq!(
            endpoint_for("https://opencode.ai/inference/go/openai/v1"),
            Some(CatalogSource::Go)
        );
        assert_eq!(
            endpoint_for("https://opencode.ai/inference/go/v1"),
            Some(CatalogSource::Go)
        );
        assert_eq!(
            CatalogSource::Go.endpoint(),
            "https://opencode.ai/inference/go/v1/models"
        );
        assert!(!CatalogSource::Go.drops_free_models());
    }

    #[test]
    fn other_opencode_urls_map_to_the_console_endpoint() {
        assert_eq!(
            endpoint_for("https://opencode.ai/inference/openai/v1"),
            Some(CatalogSource::Console)
        );
        assert_eq!(
            endpoint_for("https://opencode.ai"),
            Some(CatalogSource::Console)
        );
        assert_eq!(
            endpoint_for("https://gw.opencode.ai/v1"),
            Some(CatalogSource::Console)
        );
        assert_eq!(
            CatalogSource::Console.endpoint(),
            "https://opencode.ai/inference/v1/models"
        );
        assert!(CatalogSource::Console.drops_free_models());
    }

    #[test]
    fn non_opencode_or_unparsable_urls_have_no_source() {
        assert_eq!(endpoint_for("https://api.deepseek.com/v1"), None);
        assert_eq!(endpoint_for("https://notopencode.ai/inference/go/v1"), None);
        assert_eq!(endpoint_for("not a url"), None);
        assert_eq!(endpoint_for(""), None);
    }

    // --- 响应解析 -----------------------------------------------------------

    #[test]
    fn parse_list_rejects_invalid_json_and_missing_data() {
        assert!(parse_list("not json").is_err());
        assert!(parse_list("{}").is_err());
        assert!(parse_list(r#"{"data": "nope"}"#).is_err());
        assert!(parse_list("[]").is_err());
        assert_eq!(parse_list(r#"{"data": []}"#).unwrap().len(), 0);
        let entries = parse_list(&response_with(vec![go_chat("m1")])).unwrap();
        assert_eq!(entries.len(), 1);
    }

    // --- 过滤 ---------------------------------------------------------------

    #[test]
    fn filters_non_chat_and_console_free_models() {
        let entries = vec![
            json!({"id": "paid", "type": "chat", "cost": {"text": {"input": {"price": 0.1}, "output": {"price": 0.2}}}}),
            json!({"id": "free", "type": "chat", "cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}}}),
            json!({"id": "decision", "type": "decision"}),
            json!({"id": "embedding", "type": "embedding"}),
            json!({"id": "image", "type": "image"}),
            json!({"type": "chat"}),
            json!({"id": "   ", "type": "chat"}),
            json!("not an object"),
        ];
        // Go 列表只剔除非 chat，不剔除免费模型。
        let go = build_models(
            &entries,
            "p",
            "https://opencode.ai/inference/go/openai/v1",
            CatalogSource::Go,
        );
        assert_eq!(ids(&go), vec!["free", "paid"]);
        // Console 列表额外剔除全零价格（免费）模型。
        let console = build_models(
            &entries,
            "p",
            "https://opencode.ai/inference/v1",
            CatalogSource::Console,
        );
        assert_eq!(ids(&console), vec!["paid"]);

        // 价格字段缺失时按 0 处理：Go 保留，Console 视为免费剔除。
        let missing_cost = vec![json!({"id": "no-cost", "type": "chat"})];
        assert_eq!(
            build_models(
                &missing_cost,
                "p",
                "https://opencode.ai/inference/go/openai/v1",
                CatalogSource::Go
            )
            .len(),
            1
        );
        assert!(build_models(
            &missing_cost,
            "p",
            "https://opencode.ai/inference/v1",
            CatalogSource::Console
        )
        .is_empty());
    }

    // --- 字段映射 -----------------------------------------------------------

    #[test]
    fn maps_fields_and_falls_back_when_missing() {
        let entries = vec![
            go_chat("full"),
            json!({"id": "sparse", "type": "chat"}),
            json!({
                "id": "text-only",
                "type": "chat",
                "modalities": {"input": ["text"]},
                "cost": {"text": {"input": {"price": 1.0}, "output": {"price": 2.0}}}
            }),
        ];
        let models = build_models(
            &entries,
            "opencode-go",
            "https://opencode.ai/inference/go/openai/v1",
            CatalogSource::Go,
        );
        assert_eq!(ids(&models), vec!["full", "sparse", "text-only"]);

        // 完整条目：所有字段按 PRD 设计 6 映射。
        let full = &models[0];
        assert_eq!(full["id"], "full");
        assert_eq!(full["name"], "Name full");
        assert_eq!(full["api"], "openai-completions");
        assert_eq!(full["provider"], "opencode-go");
        assert_eq!(
            full["baseUrl"],
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert_eq!(full["contextWindow"], 200000);
        assert_eq!(full["maxTokens"], 32000);
        assert_eq!(full["reasoning"], true);
        assert_eq!(full["input"], json!(["text", "image"]));
        assert_eq!(full["cost"]["input"], 0.15);
        assert_eq!(full["cost"]["output"], 0.6);
        assert_eq!(full["cost"]["cacheRead"], 0.02);
        assert_eq!(full["cost"]["cacheWrite"], 0.05);
        assert_eq!(full["costConfigured"], true);
        // 非目标字段不映射。
        assert!(full.get("tiers").is_none());
        assert!(full.get("thinkingLevelMap").is_none());
        assert!(full.get("compat").is_none());
        assert!(full.get("go").is_none());

        // 只有 id/type：其余字段按契约回落。
        let sparse = &models[1];
        assert_eq!(sparse["name"], "sparse");
        assert_eq!(sparse["contextWindow"], 0);
        assert_eq!(sparse["maxTokens"], 0);
        assert_eq!(sparse["reasoning"], false);
        assert_eq!(sparse["input"], json!(["text"]));
        assert_eq!(
            sparse["cost"],
            json!({"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0})
        );
        assert_eq!(sparse["costConfigured"], true);

        // 非图片模态 → 只有 text；只给出基础价时缓存价为 0。
        let text_only = &models[2];
        assert_eq!(text_only["input"], json!(["text"]));
        assert_eq!(text_only["cost"]["input"], 1.0);
        assert_eq!(text_only["cost"]["output"], 2.0);
        assert_eq!(text_only["cost"]["cacheRead"], 0.0);
        assert_eq!(text_only["cost"]["cacheWrite"], 0.0);
    }

    #[test]
    fn image_modality_requires_an_image_prefix() {
        assert!(is_image_modality("image"));
        assert!(is_image_modality("image/png"));
        assert!(is_image_modality("image/jpeg"));
        assert!(!is_image_modality("text"));
        assert!(!is_image_modality("audio/wav"));
        assert!(!is_image_modality("images/png"));
        assert!(!is_image_modality(""));
    }

    #[test]
    fn models_are_sorted_by_id_and_deduplicated() {
        let entries = vec![
            json!({"id": "zeta", "type": "chat", "name": "first zeta"}),
            json!({"id": "alpha", "type": "chat"}),
            json!({"id": "zeta", "type": "chat", "name": "second zeta"}),
            json!({"id": "mid", "type": "chat"}),
        ];
        let models = build_models(
            &entries,
            "p",
            "https://opencode.ai/inference/go/openai/v1",
            CatalogSource::Go,
        );
        assert_eq!(ids(&models), vec!["alpha", "mid", "zeta"]);
        // 同 id 保留先出现的一条，保证结果确定。
        assert_eq!(models[2]["name"], "first zeta");
    }

    // --- manifest 形状 ------------------------------------------------------

    /// 与宿主 `rpi-extensions::ProviderManifest` 同形状的测试镜像。
    ///
    /// 两端（外层与每个 provider）都启用 `deny_unknown_fields`；字段名与
    /// 宿主一致（camelCase），`requiresAuth` 默认 `true`。
    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct HostManifest {
        providers: Vec<HostProvider>,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct HostProvider {
        id: String,
        models: Vec<Model>,
        #[serde(default)]
        api_key_env: Option<String>,
        #[serde(default = "default_requires_auth")]
        requires_auth: bool,
    }

    fn default_requires_auth() -> bool {
        true
    }

    #[test]
    fn manifest_matches_the_host_provider_manifest_shape() {
        let entries = vec![go_chat("m1")];
        let models = build_models(
            &entries,
            "opencode-go",
            "https://opencode.ai/inference/go/openai/v1",
            CatalogSource::Go,
        );
        let manifest = build_manifest("opencode-go", models);

        // 只允许宿主认识的键：外层只有 providers，provider 只有 id/models。
        let outer_keys: Vec<&str> = manifest
            .as_object()
            .expect("manifest must be an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(outer_keys, vec!["providers"]);
        let provider_keys: Vec<&str> = manifest["providers"][0]
            .as_object()
            .expect("provider entry must be an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(provider_keys, vec!["id", "models"]);

        // 能按宿主同形状结构（deny_unknown_fields）反序列化回来。
        let parsed: HostManifest =
            serde_json::from_value(manifest.clone()).expect("manifest must fit host shape");
        assert_eq!(parsed.providers.len(), 1);
        let provider = &parsed.providers[0];
        assert_eq!(provider.id, "opencode-go");
        assert_eq!(provider.api_key_env, None);
        assert!(provider.requires_auth);
        assert_eq!(provider.models.len(), 1);
        let model = &provider.models[0];
        assert_eq!(model.id, "m1");
        assert_eq!(model.name, "Name m1");
        assert_eq!(model.api, Api::OpenaiCompletions);
        assert_eq!(model.provider, "opencode-go");
        assert_eq!(model.base_url, "https://opencode.ai/inference/go/openai/v1");
        assert_eq!(model.context_window, 200000);
        assert_eq!(model.max_tokens, 32000);
        assert!(model.reasoning);
        assert_eq!(model.input, vec![InputModality::Text, InputModality::Image]);
        assert_eq!(model.cost.rates.input, 0.15);
        assert_eq!(model.cost.rates.output, 0.6);
        assert_eq!(model.cost.rates.cache_read, 0.02);
        assert_eq!(model.cost.rates.cache_write, 0.05);
        assert!(model.cost_configured);

        // 反向校验：多一个未知键就应当被宿主形状拒绝。
        let extra = json!({
            "providers": [{"id": "x", "models": [], "unknownKey": 1}]
        });
        assert!(serde_json::from_value::<HostManifest>(extra).is_err());
        let extra_outer = json!({"providers": [], "unknownKey": 1});
        assert!(serde_json::from_value::<HostManifest>(extra_outer).is_err());
    }

    // --- 缓存 ---------------------------------------------------------------

    #[test]
    fn cache_is_keyed_by_endpoint_and_keeps_other_keys() {
        let dir = temp_dir("keyed");
        let path = cache_file(&dir);
        assert_eq!(
            path,
            dir.join("cache").join("opencode-catalog.json"),
            "cache must live under <agent_dir>/cache"
        );
        let go_entries = vec![go_chat("m1")];
        let console_entries = vec![go_chat("m2")];

        write_cache(&path, GO_MODELS_ENDPOINT, 1_700_000_000, &go_entries).expect("write go");
        write_cache(
            &path,
            CONSOLE_MODELS_ENDPOINT,
            1_700_000_100,
            &console_entries,
        )
        .expect("write console");

        let go = read_cache(&path, GO_MODELS_ENDPOINT).expect("go entry must exist");
        assert_eq!(go.fetched_at, 1_700_000_000);
        assert_eq!(go.models, go_entries);
        let console = read_cache(&path, CONSOLE_MODELS_ENDPOINT).expect("console entry must exist");
        assert_eq!(console.fetched_at, 1_700_000_100);
        assert_eq!(console.models, console_entries);
        // 其它端点键互不干扰：未知端点读不到任何内容。
        assert!(read_cache(&path, "https://opencode.ai/other").is_none());

        // 原子写：不应留下 .tmp 文件。
        assert!(path.is_file());
        assert!(!tmp_path_for(&path).exists());
        // 凭据不在缓存文件里（缓存只存原始列表与时间戳）。
        let raw = std::fs::read_to_string(&path).expect("cache readable");
        for needle in ["oc_sk_", "Bearer", "api_key", "apiKey", "Authorization"] {
            assert!(
                !raw.contains(needle),
                "cache must not contain credential material: {needle}"
            );
        }
        let parsed: Value = serde_json::from_str(&raw).expect("cache is valid JSON");
        assert_eq!(parsed["version"], 1);
        assert!(parsed["endpoints"][GO_MODELS_ENDPOINT]["fetchedAt"].is_u64());
        assert!(parsed["endpoints"][GO_MODELS_ENDPOINT]["models"].is_array());
    }

    #[test]
    fn corrupt_or_missing_cache_reads_as_none() {
        let dir = temp_dir("corrupt");
        let path = cache_file(&dir);
        // 文件不存在。
        assert!(read_cache(&path, GO_MODELS_ENDPOINT).is_none());

        // 目录存在但文件是垃圾。
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json at all").unwrap();
        assert!(read_cache(&path, GO_MODELS_ENDPOINT).is_none());

        // 结构不符：缺 fetchedAt / models 不是数组 / endpoints 不是对象。
        std::fs::write(
            &path,
            json!({"endpoints": {GO_MODELS_ENDPOINT: {"models": []}}}).to_string(),
        )
        .unwrap();
        assert!(read_cache(&path, GO_MODELS_ENDPOINT).is_none());
        std::fs::write(
            &path,
            json!({"endpoints": {GO_MODELS_ENDPOINT: {"fetchedAt": 1, "models": "x"}}}).to_string(),
        )
        .unwrap();
        assert!(read_cache(&path, GO_MODELS_ENDPOINT).is_none());
        std::fs::write(&path, json!({"endpoints": [1, 2]}).to_string()).unwrap();
        assert!(read_cache(&path, GO_MODELS_ENDPOINT).is_none());

        // 损坏文件上写入：从空表重建，不保留垃圾。
        write_cache(&path, GO_MODELS_ENDPOINT, 7, &[go_chat("m1")]).expect("rewrite over corrupt");
        let list = read_cache(&path, GO_MODELS_ENDPOINT).expect("rebuilt cache readable");
        assert_eq!(list.fetched_at, 7);
        assert_eq!(list.models.len(), 1);
    }

    // --- 编排（stub fetch，不联网） -----------------------------------------

    /// stub 记录的一次调用：(端点, 凭据, 超时)。
    type RecordedCall = (String, Option<String>, Duration);

    /// 多个测试共享的调用记录容器。
    type RecordedCalls = std::sync::Arc<std::sync::Mutex<Vec<RecordedCall>>>;

    /// 记录 stub 收到的实参，便于断言端点、凭据与超时。
    ///
    /// 参数：`answer` stub 固定返回的结果；`calls` 调用记录容器（由测试持有以便断言）。
    fn recording_fetch(
        answer: Result<String, String>,
        calls: RecordedCalls,
    ) -> impl Fn(&str, Option<&str>, Duration) -> Result<String, String> {
        move |url: &str, key: Option<&str>, timeout: Duration| {
            calls.lock().expect("stub lock").push((
                url.to_string(),
                key.map(str::to_string),
                timeout,
            ));
            answer.clone()
        }
    }

    /// 不关心调用记录的 stub（等价于丢弃 `RecordingCalls`）。
    fn recording_fetch_without_recording(
        answer: Result<String, String>,
    ) -> impl Fn(&str, Option<&str>, Duration) -> Result<String, String> {
        recording_fetch(answer, RecordedCalls::default())
    }

    #[test]
    fn resolve_fetches_maps_declares_and_caches_without_storing_the_key() {
        let dir = temp_dir("resolve-live");
        let path = cache_file(&dir);
        let body = response_with(vec![go_chat("zeta"), go_chat("alpha")]);
        let calls = RecordedCalls::default();
        let fetch = recording_fetch(Ok(body), calls.clone());
        let secret = "oc_sk_super_secret_value";
        let request = CatalogRequest {
            provider_id: "opencode-go",
            base_url: "https://opencode.ai/inference/go/openai/v1",
            api_key: Some(secret),
            cache_path: Some(&path),
            now_unix: 1_700_000_000,
        };

        let prepared = resolve(&request, &fetch).expect("resolve must succeed");
        assert_eq!(
            ids(prepared.manifest["providers"][0]["models"]
                .as_array()
                .unwrap()),
            vec!["alpha", "zeta"]
        );
        assert!(prepared
            .logs
            .iter()
            .any(|line| line.contains("declared 2 models")));
        // stub 收到的：Go 端点、带 key、短超时。
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, GO_MODELS_ENDPOINT);
        assert_eq!(calls[0].1.as_deref(), Some(secret));
        assert!(calls[0].2 <= Duration::from_secs(2));
        assert!(calls[0].2 >= Duration::from_millis(1500));

        // 缓存已写入且不含 key；manifest 本身也不含 key。
        let raw = std::fs::read_to_string(&path).expect("cache written");
        assert!(!raw.contains(secret), "api key must not reach the cache");
        assert_eq!(
            read_cache(&path, GO_MODELS_ENDPOINT).unwrap().fetched_at,
            1_700_000_000
        );
        assert!(!prepared.manifest.to_string().contains(secret));
        assert!(prepared.logs.iter().all(|line| !line.contains(secret)));
    }

    #[test]
    fn resolve_requests_anonymously_without_a_key() {
        let dir = temp_dir("resolve-anon");
        let path = cache_file(&dir);
        let body = response_with(vec![go_chat("m1")]);
        let calls = RecordedCalls::default();
        let fetch = recording_fetch(Ok(body), calls.clone());
        let request = CatalogRequest {
            provider_id: "p",
            base_url: "https://opencode.ai/inference/go/openai/v1",
            api_key: None,
            cache_path: Some(&path),
            now_unix: 10,
        };
        resolve(&request, &fetch).expect("anonymous resolve must succeed");
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, None, "no key → no Authorization header");
    }

    #[test]
    fn resolve_uses_a_fresh_cache_and_skips_the_network_request() {
        let dir = temp_dir("resolve-fresh");
        let path = cache_file(&dir);
        let seeded_at = 5_000;
        write_cache(&path, GO_MODELS_ENDPOINT, seeded_at, &[go_chat("cached")])
            .expect("seed cache");
        let calls = RecordedCalls::default();
        let fetch = recording_fetch(Ok(response_with(vec![go_chat("live")])), calls.clone());
        // 年龄 = TTL - 1：仍属新鲜，应直接命中缓存。
        let request = CatalogRequest {
            provider_id: "opencode-go",
            base_url: "https://opencode.ai/inference/go/openai/v1",
            api_key: None,
            cache_path: Some(&path),
            now_unix: seeded_at + CACHE_TTL_SECS - 1,
        };

        let prepared = resolve(&request, &fetch).expect("fresh cache must resolve");
        assert_eq!(
            ids(prepared.manifest["providers"][0]["models"]
                .as_array()
                .unwrap()),
            vec!["cached"]
        );
        assert!(
            calls.lock().unwrap().is_empty(),
            "fresh cache must not hit the network"
        );
        let line = prepared
            .logs
            .iter()
            .find(|line| line.contains("using fresh cache"))
            .expect("fresh cache hit must be logged");
        assert!(line.contains("86399s old"), "age missing: {line}");
        assert!(
            line.contains("skipped fetch"),
            "skip must be logged: {line}"
        );
        // 未重新拉取，缓存时间戳保持原值。
        assert_eq!(
            read_cache(&path, GO_MODELS_ENDPOINT).unwrap().fetched_at,
            seeded_at
        );
    }

    #[test]
    fn resolve_refetches_once_the_cache_reaches_the_ttl_boundary() {
        let dir = temp_dir("resolve-ttl-edge");
        let path = cache_file(&dir);
        let seeded_at = 5_000;
        write_cache(&path, GO_MODELS_ENDPOINT, seeded_at, &[go_chat("cached")])
            .expect("seed cache");
        let calls = RecordedCalls::default();
        let fetch = recording_fetch(Ok(response_with(vec![go_chat("live")])), calls.clone());
        // 年龄恰好等于 TTL：不再算新鲜，必须重新拉取。
        let request = CatalogRequest {
            provider_id: "opencode-go",
            base_url: "https://opencode.ai/inference/go/openai/v1",
            api_key: None,
            cache_path: Some(&path),
            now_unix: seeded_at + CACHE_TTL_SECS,
        };

        let prepared = resolve(&request, &fetch).expect("expired cache must refetch");
        assert_eq!(
            ids(prepared.manifest["providers"][0]["models"]
                .as_array()
                .unwrap()),
            vec!["live"]
        );
        assert_eq!(calls.lock().unwrap().len(), 1, "ttl boundary must fetch");
        assert!(prepared
            .logs
            .iter()
            .any(|line| line.contains("declared 1 models")));
        assert_eq!(
            read_cache(&path, GO_MODELS_ENDPOINT).unwrap().fetched_at,
            seeded_at + CACHE_TTL_SECS
        );
    }

    #[test]
    fn is_fresh_only_accepts_ages_below_the_ttl() {
        assert!(is_fresh(0));
        assert!(is_fresh(CACHE_TTL_SECS - 1));
        assert!(!is_fresh(CACHE_TTL_SECS));
        assert!(!is_fresh(CACHE_TTL_SECS + 1));
    }

    #[test]
    fn resolve_falls_back_to_cache_on_transport_or_parse_errors_with_age() {
        let dir = temp_dir("resolve-fallback");
        let path = cache_file(&dir);
        // 先写入一份超过 TTL（1 天）的陈旧缓存，确保会先尝试拉取。
        let fetched_at = 1_000;
        write_cache(&path, GO_MODELS_ENDPOINT, fetched_at, &[go_chat("cached")])
            .expect("seed cache");
        let now = fetched_at + CACHE_TTL_SECS + 60;

        // 场景 1：超时 / 传输错误。
        let fetch =
            recording_fetch_without_recording(Err("transport error (timed out)".to_string()));
        let request = CatalogRequest {
            provider_id: "opencode-go",
            base_url: "https://opencode.ai/inference/go/openai/v1",
            api_key: None,
            cache_path: Some(&path),
            now_unix: now,
        };
        let prepared = resolve(&request, &fetch).expect("cache must rescue a timeout");
        assert_eq!(
            ids(prepared.manifest["providers"][0]["models"]
                .as_array()
                .unwrap()),
            vec!["cached"]
        );
        let hit_line = prepared
            .logs
            .iter()
            .find(|line| line.contains("using cache"))
            .expect("cache hit must be logged");
        assert!(hit_line.contains("86460s old"), "age missing: {hit_line}");
        assert!(hit_line.contains("transport error (timed out)"));

        // 场景 2：200 但非法 JSON。
        let fetch = recording_fetch_without_recording(Ok("{not json".to_string()));
        let prepared = resolve(&request, &fetch).expect("cache must rescue invalid JSON");
        assert_eq!(
            ids(prepared.manifest["providers"][0]["models"]
                .as_array()
                .unwrap()),
            vec!["cached"]
        );
        assert!(prepared
            .logs
            .iter()
            .any(|line| line.contains("invalid response")));

        // 场景 3：JSON 合法但缺少 data 数组（或 data 不是数组）。
        for body in ["{}", r#"{"data": "nope"}"#] {
            let fetch = recording_fetch_without_recording(Ok(body.to_string()));
            let prepared = resolve(&request, &fetch).expect("cache must rescue missing data");
            assert_eq!(
                ids(prepared.manifest["providers"][0]["models"]
                    .as_array()
                    .unwrap()),
                vec!["cached"]
            );
            assert!(prepared
                .logs
                .iter()
                .any(|line| line.contains("no `data` array")));
        }

        // 场景 4：HTTP 非 200。
        let fetch = recording_fetch_without_recording(Err("HTTP 503".to_string()));
        let prepared = resolve(&request, &fetch).expect("cache must rescue HTTP errors");
        assert!(prepared.logs.iter().any(|line| line.contains("HTTP 503")));
    }

    #[test]
    fn resolve_declares_nothing_when_fetch_and_cache_both_fail() {
        let dir = temp_dir("resolve-nothing");
        let path = cache_file(&dir);
        let fetch = recording_fetch_without_recording(Err("HTTP 500".to_string()));
        let request = CatalogRequest {
            provider_id: "opencode-go",
            base_url: "https://opencode.ai/inference/go/openai/v1",
            api_key: None,
            cache_path: Some(&path),
            now_unix: 5,
        };
        let error = resolve(&request, &fetch).expect_err("no cache → must not declare");
        assert!(error.contains("no cache"), "reason must explain: {error}");
        assert!(error.contains("HTTP 500"));

        // 没有缓存路径（拿不到 agent 目录）时同样不声明，但不 panic。
        let request = CatalogRequest {
            cache_path: None,
            ..request
        };
        assert!(resolve(&request, &fetch).is_err());
    }

    #[test]
    fn resolve_skips_declaration_when_no_chat_model_survives_filtering() {
        let dir = temp_dir("resolve-empty");
        let path = cache_file(&dir);
        // Console 端点只返回免费模型 → 过滤后为空 → 不声明，也不写缓存。
        let body = response_with(vec![json!({
            "id": "free",
            "type": "chat",
            "cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}}
        })]);
        let fetch = recording_fetch_without_recording(Ok(body));
        let request = CatalogRequest {
            provider_id: "opencode",
            base_url: "https://opencode.ai/inference/openai/v1",
            api_key: None,
            cache_path: Some(&path),
            now_unix: 5,
        };
        let error = resolve(&request, &fetch).expect_err("filtered-empty must not declare");
        assert!(error.contains("no usable chat models"), "{error}");
        assert!(!path.exists(), "empty result must not poison the cache");
    }

    #[test]
    fn resolve_declares_without_a_cache_path() {
        let body = response_with(vec![go_chat("m1")]);
        let fetch = recording_fetch_without_recording(Ok(body));
        let request = CatalogRequest {
            provider_id: "opencode-go",
            base_url: "https://opencode.ai/inference/go/openai/v1",
            api_key: None,
            cache_path: None,
            now_unix: 5,
        };
        let prepared = resolve(&request, &fetch).expect("no cache path still declares");
        assert_eq!(
            ids(prepared.manifest["providers"][0]["models"]
                .as_array()
                .unwrap()),
            vec!["m1"]
        );
    }

    #[test]
    fn resolve_rejects_unsupported_base_urls_without_calling_fetch() {
        let calls = RecordedCalls::default();
        let fetch = recording_fetch(Ok(response_with(vec![go_chat("m1")])), calls.clone());
        let request = CatalogRequest {
            provider_id: "other",
            base_url: "https://api.deepseek.com/v1",
            api_key: None,
            cache_path: None,
            now_unix: 5,
        };
        let error = resolve(&request, &fetch).expect_err("non-opencode URL is unsupported");
        assert!(error.contains("unsupported baseUrl"), "{error}");
        assert!(calls.lock().unwrap().is_empty(), "must not hit the network");
    }

    #[test]
    fn cache_write_failure_is_logged_but_declaration_survives() {
        let dir = temp_dir("resolve-cache-fail");
        // 把缓存路径的父目录做成普通文件：create_dir_all 必然失败。
        let blocked = dir.join("blocked");
        std::fs::write(&blocked, "not a directory").unwrap();
        let path = blocked.join("opencode-catalog.json");
        let body = response_with(vec![go_chat("m1")]);
        let fetch = recording_fetch_without_recording(Ok(body));
        let request = CatalogRequest {
            provider_id: "opencode-go",
            base_url: "https://opencode.ai/inference/go/openai/v1",
            api_key: None,
            cache_path: Some(&path),
            now_unix: 5,
        };
        let prepared = resolve(&request, &fetch).expect("cache failure must not block declare");
        assert_eq!(
            ids(prepared.manifest["providers"][0]["models"]
                .as_array()
                .unwrap()),
            vec!["m1"]
        );
        assert!(
            prepared
                .logs
                .iter()
                .any(|line| line.contains("cannot create cache dir")),
            "logs: {:?}",
            prepared.logs
        );
    }

    // --- 开关与日志 ---------------------------------------------------------

    #[test]
    fn enabled_requires_both_provider_and_catalog() {
        let on = FeatureToggles {
            provider: true,
            catalog: true,
            ..FeatureToggles::default()
        };
        assert!(enabled(&on));
        assert!(!enabled(&FeatureToggles {
            catalog: false,
            ..FeatureToggles::default()
        }));
        assert!(!enabled(&FeatureToggles {
            provider: false,
            ..FeatureToggles::default()
        }));
        // 缺省（Default）必须开启。
        assert!(enabled(&FeatureToggles::default()));
    }

    #[test]
    fn diagnostics_are_flattened_to_a_single_line() {
        assert_eq!(single_line("a\nb\r\nc"), "a b  c");
        assert_eq!(single_line("plain"), "plain");
        assert!(LOG_PREFIX.starts_with("rpi-opencode-extras: opencode catalog: "));
        assert!(!LOG_PREFIX.contains('\n'));
    }

    #[test]
    fn body_reader_caps_oversized_responses() {
        let small: &[u8] = b"{\"data\":[]}";
        assert_eq!(read_capped(small).unwrap(), "{\"data\":[]}");
        // 恰好超上限 1 字节即报错。
        let oversized = vec![b'x'; (MAX_RESPONSE_BYTES + 1) as usize];
        let error = read_capped(oversized.as_slice()).expect_err("oversized body must fail");
        assert!(error.contains("exceeds"), "{error}");
        // 恰好等于上限仍可读（只是多半不是合法 JSON，由 parse_list 判定）。
        let at_limit = vec![b'x'; MAX_RESPONSE_BYTES as usize];
        assert!(read_capped(at_limit.as_slice()).is_ok());
    }
}
