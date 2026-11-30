mod admin;
mod admin_ui;
mod anthropic;
mod common;
mod http_client;
mod image_resize;
mod kiro;
mod model;
pub mod token;

#[cfg(test)]
mod credential_startup_tests;

use std::collections::HashMap;
use std::sync::Arc;

use clap::Parser;
use kiro::endpoint::{CliEndpoint, IdeEndpoint, KiroEndpoint};
use kiro::model::credentials::{CredentialsConfig, KiroCredentials};
use kiro::provider::KiroProvider;
use kiro::token_manager::MultiTokenManager;
use model::arg::Args;
use model::config::Config;

#[tokio::main]
async fn main() {
    // 解析命令行参数
    let args = Args::parse();

    // 初始化日志
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // 解析配置/凭证路径
    let config_path = args
        .config
        .unwrap_or_else(|| Config::default_config_path().to_string());
    let credentials_path = args
        .credentials
        .unwrap_or_else(|| KiroCredentials::default_credentials_path().to_string());

    if args.deduplicate_credentials {
        match kiro::credential_dedup::run(
            std::path::Path::new(&credentials_path),
            args.apply_credential_dedup,
        ) {
            Ok(report) => println!("{}", serde_json::to_string_pretty(&report).unwrap()),
            Err(error) => {
                eprintln!("凭据去重失败：{error:#}");
                std::process::exit(1);
            }
        }
        return;
    }

    // 文件不存在时自动初始化（Docker 首次部署友好）
    ensure_config_files(&config_path, &credentials_path);

    // 加载配置
    let config = Config::load(&config_path).unwrap_or_else(|e| {
        tracing::error!("加载配置失败: {}", e);
        std::process::exit(1);
    });
    let balance_refresh_interval = config
        .resolve_balance_refresh_interval(std::env::var("KIRO_RS_BALANCE_REFRESH_INTERVAL_SECS"))
        .unwrap_or_else(|error| {
            tracing::error!("余额后台刷新配置无效: {}", error);
            std::process::exit(1);
        });

    // 加载凭证（支持单对象或数组格式）
    let credentials_config = CredentialsConfig::load(&credentials_path).unwrap_or_else(|e| {
        tracing::error!("加载凭证失败: {}", e);
        std::process::exit(1);
    });

    // 判断是否为多凭据格式（用于刷新后回写）
    let is_multiple_format = credentials_config.is_multiple();

    // 转换为按优先级排序的凭据列表
    let mut credentials_list = credentials_config.into_sorted_credentials();

    // 检查 KIRO_API_KEY 环境变量，自动创建 API Key 凭据
    if let Ok(kiro_api_key) = std::env::var("KIRO_API_KEY") {
        merge_environment_api_key(&mut credentials_list, kiro_api_key);
    }

    let duplicate_groups = kiro::credential_dedup::duplicate_groups(&credentials_list);
    if !duplicate_groups.is_empty() {
        tracing::warn!(
            groups = duplicate_groups.len(),
            "发现历史重复凭据；停止服务后使用 --deduplicate-credentials 预览，确认后加 --apply-credential-dedup 清理"
        );
    }

    tracing::info!("已加载 {} 个凭据配置", credentials_list.len());

    // 仅显示安全的元数据，避免在日志里泄露 token / client_secret
    let first_credentials = credentials_list.first().cloned().unwrap_or_default();
    tracing::debug!(
        id = ?first_credentials.id,
        email = ?first_credentials.email,
        auth_method = ?first_credentials.auth_method,
        priority = first_credentials.priority,
        endpoint = ?first_credentials.endpoint,
        "已选定主凭证"
    );

    let configured_api_key = config.api_key.clone().filter(|k| !k.trim().is_empty());

    // 构建代理配置（空字符串视为未配置）
    let proxy_config = config
        .proxy_url
        .as_ref()
        .filter(|url| !url.trim().is_empty())
        .map(|url| {
            let mut proxy = http_client::ProxyConfig::new(url);
            if let (Some(username), Some(password)) =
                (&config.proxy_username, &config.proxy_password)
            {
                proxy = proxy.with_auth(username, password);
            }
            proxy
        });

    if proxy_config.is_some() {
        tracing::info!("已配置 HTTP 代理: {}", config.proxy_url.as_ref().unwrap());
    }

    // 启动 Kiro IDE 版本自动获取：从官方元数据端点拉取 currentRelease，
    // 用于流式端点 User-Agent（替代写死的版本号）；失败时回退 config.kiroVersion。
    kiro::kiro_version::spawn_refresher(
        proxy_config.clone(),
        config.tls_backend,
        std::time::Duration::from_secs(12 * 3600),
    );

    // 构建端点注册表
    let mut endpoints: HashMap<String, Arc<dyn KiroEndpoint>> = HashMap::new();
    {
        let ide = IdeEndpoint::new();
        endpoints.insert(ide.name().to_string(), Arc::new(ide));
        let cli = CliEndpoint::new();
        endpoints.insert(cli.name().to_string(), Arc::new(cli));
    }

    // 校验默认端点存在
    if !endpoints.contains_key(&config.default_endpoint) {
        tracing::error!("默认端点 \"{}\" 未注册", config.default_endpoint);
        std::process::exit(1);
    }

    // 校验所有凭据声明的端点都已注册
    for cred in &credentials_list {
        let name = cred.endpoint.as_deref().unwrap_or(&config.default_endpoint);
        if !endpoints.contains_key(name) {
            tracing::error!(
                "凭据 id={:?} 指定了未知端点 \"{}\"（已注册: {:?}）",
                cred.id,
                name,
                endpoints.keys().collect::<Vec<_>>()
            );
            std::process::exit(1);
        }
    }

    let endpoint_names: Vec<String> = endpoints.keys().cloned().collect();

    // 创建 MultiTokenManager 和 KiroProvider
    let token_manager = MultiTokenManager::new(
        config.clone(),
        credentials_list,
        proxy_config.clone(),
        Some(credentials_path.into()),
        is_multiple_format,
    )
    .unwrap_or_else(|e| {
        tracing::error!("创建 Token 管理器失败: {}", e);
        std::process::exit(1);
    });
    let token_manager = Arc::new(token_manager);
    token_manager.start_model_cache_warmer();
    let mut kiro_provider = KiroProvider::new(
        token_manager.clone(),
        endpoints,
        config.default_endpoint.clone(),
    );
    if config.cost_tracking_enabled {
        let dir = token_manager.cache_dir().unwrap_or_else(|| ".".into());
        match admin::costs::CostStore::open(dir.join("costs.db")) {
            Ok(store) => kiro_provider.set_cost_store(store),
            Err(error) => tracing::error!(%error, "账号成本账本无法打开"),
        }
    }
    let kiro_provider = Arc::new(kiro_provider);

    // 初始化自定义模型注册表（启动时装载一次，运行期只读）
    model::custom_models::init(config.custom_models.clone());

    // 初始化 count_tokens 配置
    token::init_config(token::CountTokensConfig {
        api_url: config.count_tokens_api_url.clone(),
        api_key: config.count_tokens_api_key.clone(),
        auth_type: config.count_tokens_auth_type.clone(),
        proxy: proxy_config,
        tls_backend: config.tls_backend,
    });

    // 客户端 Key 管理器 + 用量记录器 + 聚合器（与凭据文件同目录）
    let cache_dir = token_manager
        .cache_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let client_keys_path = admin::client_keys::default_path_in(&cache_dir);
    let client_key_manager = std::sync::Arc::new(
        admin::ClientKeyManager::load(&client_keys_path).unwrap_or_else(|e| {
            tracing::warn!(
                "加载客户端 Key 失败 ({}): {}",
                client_keys_path.display(),
                e
            );
            admin::ClientKeyManager::new()
        }),
    );
    let usage_recorder = std::sync::Arc::new(admin::UsageRecorder::with_retention(
        cache_dir.clone(),
        config.usage_log_retention_days as i64,
    ));
    let usage_aggregator = std::sync::Arc::new(admin::UsageAggregator::new());
    usage_aggregator.rebuild_from_logs(&cache_dir);

    // 账号分组注册表（持久化到 groups.json）。
    // 启动时若文件不存在则首次创建，并把现有凭据 / 客户端 Key 的 groups 字段反向迁移进去，
    // 保证老用户升级后所有已用分组都自动注册，不会因为本次改造而消失。
    let groups_path = admin::groups::default_path_in(&cache_dir);
    let group_manager =
        std::sync::Arc::new(admin::GroupManager::load(&groups_path).unwrap_or_else(|e| {
            tracing::warn!("加载分组注册表失败 ({}): {}", groups_path.display(), e);
            admin::GroupManager::new()
        }));
    {
        let mut all_used: Vec<String> = token_manager.list_credential_groups();
        all_used.extend(client_key_manager.used_group_names());
        let added = group_manager.bootstrap_from_existing(all_used);
        if added > 0 {
            tracing::info!("分组注册表：自动迁移 {} 个已用分组", added);
        }
    }
    // 让调度器能解析分组级负载均衡 / 优先级反转覆盖。
    token_manager.set_group_manager(group_manager.clone());

    // 请求链路追踪存储（SQLite，traces.db）。失败不致命：trace 不可用但服务正常。
    let trace_store: Option<admin::SharedTraceStore> = match admin::TraceStore::open(
        cache_dir.join("traces.db"),
        config.trace_enabled,
        config.trace_retention_days,
    ) {
        Ok(s) => Some(std::sync::Arc::new(s)),
        Err(e) => {
            tracing::warn!("打开 traces.db 失败，请求链路追踪不可用: {}", e);
            None
        }
    };

    // 启动后定期清理过期 usage_log 与 trace 记录
    {
        let recorder = usage_recorder.clone();
        let trace_store = trace_store.clone();
        tokio::spawn(async move {
            let day = std::time::Duration::from_secs(24 * 3600);
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            loop {
                recorder.cleanup_old_logs();
                if let Some(ts) = &trace_store {
                    ts.cleanup();
                }
                tokio::time::sleep(day).await;
            }
        });
    }

    if let Some(initial_key) = configured_api_key.as_ref() {
        client_key_manager.sync_system_key(
            "默认密钥".to_string(),
            Some("由 config.json apiKey 自动同步（系统密钥）".to_string()),
            initial_key.clone(),
        );
    }

    // CacheMeter：本地计量模拟，支持可选 Redis 共享元数据层；不承载真实 KV Cache。
    // 容量 / 落盘 / 落盘间隔 / miss 诊断四项均为「config.json > 环境变量 > 内置默认」，
    // 在这里解析一次后通过 builder 注入，运行时不可改（改 = 改配置 + 重启）。
    use anthropic::cache_metering::CacheMeter;
    let cache_metering_enabled = config
        .cache_metering_enabled
        .or_else(CacheMeter::metering_enabled_from_env)
        .unwrap_or(true);
    let cache_metering_capacity = CacheMeter::resolve_capacity(
        config.cache_metering_capacity,
        CacheMeter::capacity_from_env(),
    );
    let cache_metering_persist = config
        .cache_metering_persist_enabled
        .or_else(CacheMeter::persist_enabled_from_env)
        .unwrap_or(false);
    let cache_metering_flush_interval = CacheMeter::resolve_flush_interval_secs(
        config.cache_metering_flush_interval_secs,
        CacheMeter::flush_interval_from_env(),
    );
    let cache_metering_miss_diagnostics = config
        .cache_metering_miss_diagnostics
        .or_else(CacheMeter::miss_diagnostics_from_env)
        .unwrap_or(true);

    let cache_metering_snapshot = cache_dir.join("cache_metering.json");
    let cache_metering_persist_path = if cache_metering_persist {
        Some(cache_metering_snapshot.clone())
    } else {
        // 关闭时不读、不写，也不删除已有文件（留给回滚）
        if let Ok(meta) = std::fs::metadata(&cache_metering_snapshot) {
            tracing::info!(
                "prompt cache 快照持久化已关闭，忽略 {}（{} 字节）",
                cache_metering_snapshot.display(),
                meta.len()
            );
        }
        None
    };

    let cache_meter = std::sync::Arc::new(
        CacheMeter::from_env(cache_metering_persist_path)
            .await
            .with_enabled(cache_metering_enabled)
            .with_capacity(cache_metering_capacity)
            .with_flush_interval_secs(cache_metering_flush_interval)
            .with_miss_diagnostics(cache_metering_miss_diagnostics),
    );
    cache_meter.clone().spawn_background();
    if !cache_metering_enabled {
        tracing::info!("本地 prompt cache 计量模拟已关闭，usage 将全量计入 input_tokens");
    } else {
        tracing::info!(
            "本地 prompt cache 计量模拟已开启：capacity={}（约 {} req/s @ 4 断点 / 300s TTL），\
             persist={}，flush_interval={}s，miss_diagnostics={}",
            cache_metering_capacity,
            cache_metering_capacity / (4 * 300),
            cache_metering_persist,
            cache_metering_flush_interval,
            cache_metering_miss_diagnostics
        );
    }

    // 会话粘性路由：绑定表过期条目定期清理（lookup 只顺手清自己命中的那条）
    {
        let affinity = token_manager.session_affinity();
        if affinity.is_enabled() {
            tracing::info!(
                "会话粘性路由已开启，TTL {}s：同一会话优先沿用上一轮凭据以保住上游 prompt cache",
                affinity.ttl_secs()
            );
        } else {
            tracing::info!("会话粘性路由已关闭");
        }
        let tm = token_manager.clone();
        tokio::spawn(async move {
            let interval = std::time::Duration::from_secs(300);
            loop {
                tokio::time::sleep(interval).await;
                tm.session_affinity().evict_expired();
            }
        });
    }

    let custom_headers_manager = model::custom_headers::CustomHeadersManager::new(
        config.custom_headers.clone(),
    );
    let refusal_fallback_manager = model::refusal_fallback::RefusalFallbackManager::new(
        config.refusal_fallback.clone(),
    );
    {
        let fb_cfg = refusal_fallback_manager.config();
        if fb_cfg.enabled {
            tracing::info!(
                rules = fb_cfg.models.len(),
                session_ttl_secs = fb_cfg.session_ttl_secs,
                "内容过滤拒答自动回退已开启"
            );
        }
        let mgr = refusal_fallback_manager.clone();
        tokio::spawn(async move {
            let interval = std::time::Duration::from_secs(300);
            loop {
                tokio::time::sleep(interval).await;
                mgr.evict_expired();
            }
        });
    }

    let anthropic_state = anthropic::middleware::AppState::new(
        config.extract_thinking,
        config.tool_compatibility_mode,
    )
    .with_shared_kiro_provider(kiro_provider.clone())
    .with_usage(
        Some(client_key_manager.clone()),
        Some(usage_recorder.clone()),
        Some(usage_aggregator.clone()),
    )
    .with_cache_meter(Some(cache_meter.clone()))
    .with_trace_store(trace_store.clone())
    .with_custom_headers(Some(custom_headers_manager.clone()))
    .with_refusal_fallback(Some(refusal_fallback_manager.clone()));
    let anthropic_app = anthropic::router::create_router_with_state(anthropic_state);

    // 构建 Admin API 路由（配置了非空 adminApiKey 时启用）
    // 安全检查：空字符串被视为未配置，防止空 key 绕过认证
    let app = if let Some(admin_key) = &config.admin_api_key {
        if admin_key.trim().is_empty() {
            tracing::warn!("admin_api_key 配置为空，Admin API 未启用");
            anthropic_app
        } else {
            // Admin 查询需要一个确定的 store；traces.db 打开失败时用内存兜底（仅本进程有效）
            let admin_trace_store = trace_store.clone().unwrap_or_else(|| {
                std::sync::Arc::new(
                    admin::TraceStore::open_in_memory().expect("内存 trace store 初始化失败"),
                )
            });
            let admin_service =
                admin::AdminService::new(token_manager.clone(), endpoint_names.clone())
                    .with_quota_alerts(balance_refresh_interval)
                    .with_kiro_provider(kiro_provider.clone())
                    .with_log_governance(
                        Some(admin_trace_store.clone()),
                        Some(usage_recorder.clone()),
                    )
                    .with_cache_meter(cache_meter.clone())
                    .with_custom_headers(Some(custom_headers_manager.clone()))
                    .with_refusal_fallback(Some(refusal_fallback_manager.clone()));
            let admin_state = admin::AdminState::new(
                admin_key,
                admin_service,
                client_key_manager.clone(),
                usage_aggregator.clone(),
                admin_trace_store,
                group_manager.clone(),
            );

            admin_state
                .service
                .start_balance_refresher(balance_refresh_interval);

            // 启动代理池健康检查调度器（每 5 分钟一次）
            admin_state
                .service
                .start_proxy_health_checker(std::time::Duration::from_secs(300));

            // 启动自动更新调度器：每分钟检查一次本地时间，到达 update_auto_apply_time
            // 且开启 update_auto_apply 时执行一次更新；否则静默等待。
            admin_state.service.start_auto_update_scheduler();

            let admin_app = admin::create_admin_router(admin_state);

            // 创建 Admin UI 路由
            let admin_ui_app = admin_ui::create_admin_ui_router();

            tracing::info!("Admin API 已启用");
            tracing::info!("Admin UI 已启用: /admin");
            anthropic_app
                .nest("/api/admin", admin_app)
                .nest("/admin", admin_ui_app)
                .route(
                    "/admin/",
                    axum::routing::get(|| async { axum::response::Redirect::temporary("/admin") }),
                )
        }
    } else {
        anthropic_app
    };

    // 启动服务器
    let addr = format!("{}:{}", config.host, config.port);
    tracing::info!("启动 Anthropic API 端点: {}", addr);
    tracing::info!("可用 API:");
    tracing::info!("  GET  /v1/models");
    tracing::info!("  POST /v1/messages");
    tracing::info!("  POST /v1/messages/count_tokens");
    tracing::info!("Admin API:");
    tracing::info!("  GET  /api/admin/credentials");
    tracing::info!("  POST /api/admin/credentials/:index/disabled");
    tracing::info!("  POST /api/admin/credentials/:index/priority");
    tracing::info!("  POST /api/admin/credentials/:index/reset");
    tracing::info!("  GET  /api/admin/credentials/:index/balance");
    tracing::info!("Admin UI:");
    tracing::info!("  GET  /admin");

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    // with_connect_info：把 TCP 对端地址注入请求扩展，直连部署下作为客户端 IP 的兜底
    let (stopping, stopped) = tokio::sync::oneshot::channel();
    let server = async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .with_graceful_shutdown(async move {
                shutdown_signal().await;
                tracing::info!("收到退出信号，停止接单并等待在途请求");
                let _ = stopping.send(());
            }).await
    };
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => {
            if let Err(error) = result { tracing::error!(%error, "HTTP 服务退出"); }
        }
        _ = stopped => {
            match tokio::time::timeout(std::time::Duration::from_secs(30), &mut server).await {
                Ok(Ok(())) => {},
                Ok(Err(error)) => tracing::error!(%error, "HTTP 服务退出"),
                Err(_) => tracing::warn!("在途请求未在 30 秒内结束，将记录未完成的成本采集"),
            }
        }
    }
    if let Some(store) = kiro_provider.cost_store()
        && let Err(error) = store.shutdown().await {
            tracing::error!(%error, "成本账本未能完成停机排空");
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("安装 SIGTERM 处理器失败");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    { let _ = tokio::signal::ctrl_c().await; }
}

fn merge_environment_api_key(credentials: &mut Vec<KiroCredentials>, api_key: String) {
    if api_key.trim().is_empty() {
        tracing::warn!("KIRO_API_KEY 环境变量已设置但为空，视为未配置");
        return;
    }
    if credentials.iter().any(|credential| credential.kiro_api_key.as_deref() == Some(&api_key)) {
        tracing::info!("KIRO_API_KEY 已存在于凭据文件，沿用原记录及其配置");
        return;
    }
    tracing::info!("检测到新的 KIRO_API_KEY，添加 API Key 凭据");
    credentials.insert(0, KiroCredentials {
        kiro_api_key: Some(api_key),
        auth_method: Some("api_key".to_string()),
        priority: 0,
        created_at: Some(chrono::Utc::now().to_rfc3339()),
        ..Default::default()
    });
}

/// 文件不存在时初始化配置/凭证文件
///
/// - `config.json`：写入带随机 `apiKey`（每次启动同步为系统 Key）/ `adminApiKey`（管理面板登录密钥）
///   的最小默认配置；`host` 设为 `0.0.0.0` 以适配容器场景，端口/默认端点等其余字段沿用代码默认值。
/// - `credentials.json`：写入空数组 `[]`，便于后续通过 Admin UI 添加凭据。
///
/// 任一步失败都仅打印警告，不中断启动；后续 `Config::load` / `CredentialsConfig::load`
/// 仍会按既有逻辑处理（失败再退出）。
fn ensure_config_files(config_path: &str, credentials_path: &str) {
    let config_p = std::path::Path::new(config_path);
    if !config_p.exists() {
        if let Some(parent) = config_p.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    tracing::warn!("创建配置目录失败 {}: {}", parent.display(), e);
                }
            }
        }
        let api_key = format!("sk-kiro-rs-{}", random_token(24));
        let admin_api_key = format!("sk-admin-{}", random_token(24));
        let default = serde_json::json!({
            "host": "0.0.0.0",
            "port": 8990,
            "apiKey": api_key,
            "adminApiKey": admin_api_key,
            "region": "us-east-1",
            "tlsBackend": "rustls",
            "defaultEndpoint": "ide"
        });
        match serde_json::to_string_pretty(&default)
            .map_err(anyhow::Error::from)
            .and_then(|s| std::fs::write(config_p, s).map_err(anyhow::Error::from))
        {
            Ok(_) => {
                tracing::info!("已生成默认配置: {}", config_p.display());
                tracing::info!("  apiKey      = {}（每次启动时同步为系统 Key）", api_key);
                tracing::info!("  adminApiKey = {}（管理面板登录密钥）", admin_api_key);
                tracing::info!("请妥善保存上述密钥，可在配置文件中修改");
            }
            Err(e) => tracing::warn!("写入默认配置失败 {}: {}", config_p.display(), e),
        }
    }

    let cred_p = std::path::Path::new(credentials_path);
    if !cred_p.exists() {
        if let Some(parent) = cred_p.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    tracing::warn!("创建凭证目录失败 {}: {}", parent.display(), e);
                }
            }
        }
        if let Err(e) = std::fs::write(cred_p, "[]\n") {
            tracing::warn!("写入空凭证文件失败 {}: {}", cred_p.display(), e);
        } else {
            tracing::info!(
                "已生成空凭证文件: {}（可通过 Admin UI 添加凭据）",
                cred_p.display()
            );
        }
    }
}

/// 生成一段长度为 `len` 的字母数字随机字符串，用于默认 API Key
fn random_token(len: usize) -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    (0..len)
        .map(|_| {
            let idx = fastrand::usize(..CHARSET.len());
            CHARSET[idx] as char
        })
        .collect()
}
