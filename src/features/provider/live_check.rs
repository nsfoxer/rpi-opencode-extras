//! 联网集成检查（`#[ignore]`，默认不跑）。
//!
//! 默认测试套件必须离线可跑，因此这里把真实网络调用隔离在 `#[ignore]` 后面。
//! 需要显式执行：
//!
//! ```sh
//! cargo test --offline -- --ignored --nocapture live_catalog
//! ```
//!
//! 它验证的是"整条链路真能跑通"：真实 GET opencode 模型列表 → 解析 → 过滤/映射 →
//! manifest 形状。单测只用 stub 覆盖分支，这一段必须靠真实端点证明。
//! 输出里**绝不打印**任何 apiKey。

/// 真实拉取 Go / Console 两个模型列表并检查映射结果。
///
/// 断言：
/// 1. 匿名 GET Go 列表返回可用的 chat 模型（≥ 10 条），`id` 升序且唯一；
/// 2. 每条映射后的模型都有完整字段（api / provider / baseUrl / contextWindow /
///    maxTokens / cost / costConfigured），缺字段按契约回落为 0/false；
/// 3. Console 列表过滤后不含全零价格（免费）模型；
/// 4. 若 `models.json` 里有 opencode.ai provider 的 apiKey，带 key 拉取同样成功，
///    且 manifest 文本里不含 key。
#[test]
#[ignore = "requires network access to opencode.ai"]
fn live_catalog_fetches_and_maps_models() {
    use super::catalog::{
        build_models, http_fetch, parse_list, CatalogSource, CONSOLE_MODELS_ENDPOINT,
        GO_MODELS_ENDPOINT, REQUEST_TIMEOUT,
    };

    // 第一步：匿名拉 Go 列表并映射。
    let go_body =
        http_fetch(GO_MODELS_ENDPOINT, None, REQUEST_TIMEOUT).expect("go list must answer 200");
    let go_entries = parse_list(&go_body).expect("go list must be valid JSON with data[]");
    let go_models = build_models(
        &go_entries,
        "opencode-go",
        "https://opencode.ai/inference/go/openai/v1",
        CatalogSource::Go,
    );
    println!(
        "go: {} raw entries → {} chat models",
        go_entries.len(),
        go_models.len()
    );
    assert!(
        go_models.len() >= 10,
        "expected a healthy number of go chat models, got {}",
        go_models.len()
    );
    let go_ids: Vec<&str> = go_models
        .iter()
        .filter_map(|model| model["id"].as_str())
        .collect();
    let mut sorted = go_ids.clone();
    sorted.sort_unstable();
    assert_eq!(go_ids, sorted, "models must be sorted by id");
    let mut unique = sorted.clone();
    unique.dedup();
    assert_eq!(unique.len(), sorted.len(), "ids must be unique");
    for model in &go_models {
        assert_eq!(model["api"], "openai-completions");
        assert_eq!(model["provider"], "opencode-go");
        assert_eq!(
            model["baseUrl"],
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert_eq!(model["costConfigured"], true);
        assert!(model["contextWindow"].is_u64());
        assert!(model["maxTokens"].is_u64());
        assert!(model["input"].is_array());
        assert!(model["reasoning"].is_boolean());
        assert!(model["cost"]["input"].is_number());
        assert!(model["cost"]["output"].is_number());
        assert!(model["cost"]["cacheRead"].is_number());
        assert!(model["cost"]["cacheWrite"].is_number());
    }
    let priced = go_models
        .iter()
        .filter(|model| model["cost"]["input"].as_f64().unwrap_or(0.0) > 0.0)
        .count();
    println!("go: {priced} models carry a non-zero input price");
    assert!(priced > 0, "expected at least some priced go models");

    // 第二步：匿名拉 Console 列表，确认免费（全零价格）模型被剔除。
    let console_body = http_fetch(CONSOLE_MODELS_ENDPOINT, None, REQUEST_TIMEOUT)
        .expect("console list must answer 200");
    let console_entries =
        parse_list(&console_body).expect("console list must be valid JSON with data[]");
    let console_models = build_models(
        &console_entries,
        "opencode",
        "https://opencode.ai/inference/openai/v1",
        CatalogSource::Console,
    );
    println!(
        "console: {} raw entries → {} chat models (free models dropped)",
        console_entries.len(),
        console_models.len()
    );
    assert!(
        !console_models.is_empty(),
        "console list must yield some paid chat models"
    );
    for model in &console_models {
        let input = model["cost"]["input"].as_f64().unwrap_or(0.0);
        let output = model["cost"]["output"].as_f64().unwrap_or(0.0);
        assert!(
            input > 0.0 || output > 0.0,
            "free model leaked into console catalog: {}",
            model["id"]
        );
    }

    // 第三步：若本机配置里有凭据，验证带 key 的子集拉取与"key 不进 manifest"。
    if let Ok(models) = crate::config::load_models_json() {
        let specs = crate::config::select_opencode_providers(&models);
        if let Some(spec) = specs.first() {
            if let Some(key) =
                crate::features::go_usage::api_key::key_for_provider(&models, &spec.id)
            {
                let source = super::catalog::endpoint_for(&spec.base_url)
                    .expect("discovered provider must map to a catalog source");
                let body = http_fetch(source.endpoint(), Some(&key), REQUEST_TIMEOUT)
                    .expect("keyed list must answer 200");
                let entries = parse_list(&body).expect("keyed list must be valid JSON with data[]");
                let declared = build_models(&entries, &spec.id, &spec.base_url, source);
                let manifest = super::catalog::build_manifest(&spec.id, declared);
                let text = manifest.to_string();
                println!(
                    "keyed: provider `{}` → {} models",
                    spec.id,
                    manifest["providers"][0]["models"]
                        .as_array()
                        .map_or(0, Vec::len)
                );
                assert!(
                    !text.contains(&key),
                    "api key must never reach the manifest"
                );
                assert!(!text.contains("oc_sk_"), "api key prefix leaked");
            } else {
                println!("keyed: skipped (provider `{}` has no apiKey)", spec.id);
            }
        } else {
            println!("keyed: skipped (no opencode.ai provider in models.json)");
        }
    } else {
        println!("keyed: skipped (models.json not readable)");
    }
}
