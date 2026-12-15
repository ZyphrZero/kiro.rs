//! Kiro IDE Portal 登录流程（PKCE OAuth）
//!
//! 复现 Kiro IDE 的 `https://app.kiro.dev/signin` 完整流程，统一支持：
//! 1. Social（Google / GitHub）：Portal 直接回调 `code` → `/oauth/token` 换取 Token
//! 2. Organization — 外部 IdP（Microsoft Entra ID / Okta，工作邮箱或 Start URL）：
//!    Portal 回调 `/signin/callback?login_option=external_idp&issuer_url=...&client_id=...&scopes=...`
//!    → OIDC discovery → 302 跳转至 IdP 授权页 → `/oauth/callback?code=...` → IdP token 端点换取 Token
//! 3. Organization — AWS IAM Identity Center（`login_option=awsidc`）：
//!    Portal 回调 `/signin/callback?login_option=awsidc&issuer_url=...&idc_region=...`
//!    → AWS SSO OIDC `register_client`（authorization_code）→ 302 跳转至 AWS 授权页
//!    → `/oauth/callback?code=...` → AWS SSO OIDC `/token` 换取 Token

use std::net::TcpListener;
use std::sync::Arc;

use base64::Engine as _;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::{oneshot, watch};

use crate::http_client::{ProxyConfig, build_client, build_client_no_redirect};
use crate::kiro::auth::idc;
use crate::kiro::model::credentials::external_idp_endpoint_family;
use crate::kiro::model::token_refresh::{
    ExternalIdpTokenResponse, SocialCreateTokenRequest, SocialCreateTokenResponse,
};
use crate::model::config::Config;

/// Portal 认证 URL（Kiro 网页版入口）
pub const KIRO_PORTAL_URL: &str = "https://app.kiro.dev";

/// Kiro auth service 默认端点
pub const KIRO_AUTH_ENDPOINT: &str = "https://prod.us-east-1.auth.desktop.kiro.dev";

/// 与 IDE 一致的本地回调端口候选列表
const CALLBACK_PORTS: &[u16] = &[
    3128, 4649, 6588, 8008, 9091, 49153, 50153, 51153, 52153, 53153,
];

/// Portal 登录最终回调结果（供本地回调服务器与远程手动完成共用）
#[derive(Debug, Clone)]
pub enum PortalCallbackResult {
    /// Social（Google / GitHub）授权码回调
    Social {
        code: String,
        login_option: String,
        path: String,
        /// OAuth state 参数（用于 CSRF 验证）
        state: String,
    },
    /// Organization — 外部 IdP（Entra ID / Okta 等）第二段授权码回调
    ExternalIdp {
        code: String,
        code_verifier: String,
        token_endpoint: String,
        issuer_url: String,
        client_id: String,
        scopes: String,
        redirect_uri: String,
        region: Option<String>,
    },
    /// Organization — AWS IAM Identity Center（awsidc）第二段授权码回调
    AwsIdc {
        code: String,
        code_verifier: String,
        client_id: String,
        client_secret: String,
        token_endpoint: Option<String>,
        start_url: String,
        region: String,
        redirect_uri: String,
    },
    /// 回调处理过程中发生的错误
    Error(String),
}

/// 第二段 OAuth 授权进行中的状态（由 leg-1 写入，leg-2 校验并消费）
#[derive(Debug, Clone)]
pub enum Leg2State {
    ExternalIdp {
        state: String,
        code_verifier: String,
        token_endpoint: String,
        issuer_url: String,
        client_id: String,
        scopes: String,
        redirect_uri: String,
        region: Option<String>,
    },
    AwsIdc {
        state: String,
        code_verifier: String,
        client_id: String,
        client_secret: String,
        token_endpoint: Option<String>,
        start_url: String,
        region: String,
        redirect_uri: String,
    },
}

impl Leg2State {
    fn state(&self) -> &str {
        match self {
            Leg2State::ExternalIdp { state, .. } | Leg2State::AwsIdc { state, .. } => state,
        }
    }
}

/// 单次回调请求的状态机输出
#[derive(Debug)]
pub enum CallbackAction {
    /// Leg-1 解析完成，将浏览器 302 重定向到外部 IdP 或 AWS SSO 授权页
    Redirect(String),
    /// 收到最终回调结果（成功或错误）
    Complete(PortalCallbackResult),
    /// 忽略无效/重复/state 不匹配的请求（返回 204，不关闭监听）
    Ignore,
    /// 非回调路径（如 `/favicon.ico`，返回 404）
    NotFound,
}

/// 回调状态机共享上下文（本地监听器和远程手动完成共用）
pub struct PortalCallbackContext {
    pub port: u16,
    pub expected_social_state: String,
    pub leg2: Arc<Mutex<Option<Leg2State>>>,
    pub config: Config,
    pub proxy: Option<ProxyConfig>,
}

/// 回调服务器关闭句柄
///
/// Drop 时自动向所有监听任务发送关闭信号，释放端口。
pub struct ServerHandle {
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// 绑定可用本地回环端口（127.0.0.1 必选，[::1] 尽力绑定以兼容 localhost 解析为 IPv6 的浏览器）
pub fn bind_available_port() -> anyhow::Result<(u16, std::net::TcpListener, Option<std::net::TcpListener>)>
{
    for &port in CALLBACK_PORTS {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(v4) => {
                v4.set_nonblocking(true)?;
                let v6 = TcpListener::bind(("::1", port))
                    .ok()
                    .and_then(|l| l.set_nonblocking(true).ok().map(|()| l));
                return Ok((port, v4, v6));
            }
            Err(_) => continue,
        }
    }
    anyhow::bail!(
        "所有回调端口均被占用，请确保没有其他程序占用 {:?}",
        CALLBACK_PORTS
    )
}

/// 启动本地回调服务器（支持 Social 与 Organization 两段式 OAuth 回调）
pub fn start_callback_server(
    v4_listener: std::net::TcpListener,
    v6_listener: Option<std::net::TcpListener>,
    ctx: Arc<PortalCallbackContext>,
    tx: oneshot::Sender<PortalCallbackResult>,
) -> ServerHandle {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let tx_shared = Arc::new(Mutex::new(Some(tx)));

    spawn_listener_task(
        v4_listener,
        Arc::clone(&ctx),
        Arc::clone(&tx_shared),
        shutdown_tx.clone(),
        shutdown_rx.clone(),
    );

    if let Some(v6) = v6_listener {
        spawn_listener_task(v6, ctx, tx_shared, shutdown_tx.clone(), shutdown_rx);
    }

    ServerHandle { shutdown_tx }
}

fn spawn_listener_task(
    std_listener: std::net::TcpListener,
    ctx: Arc<PortalCallbackContext>,
    tx: Arc<Mutex<Option<oneshot::Sender<PortalCallbackResult>>>>,
    shutdown_tx: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let addr = std_listener.local_addr().ok();
        let listener = match TcpListener::from_std(std_listener) {
            Ok(l) => l,
            Err(e) => {
                tracing::error!("Portal 回调服务器初始化失败 ({:?}): {}", addr, e);
                return;
            }
        };

        if let Some(a) = addr {
            tracing::info!("Portal 回调服务器已启动: http://{}", a);
        }

        loop {
            let (mut stream, _) = tokio::select! {
                result = listener.accept() => match result {
                    Ok(s) => s,
                    Err(_) => break,
                },
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        if let Some(a) = addr {
                            tracing::info!("Portal 回调服务器已关闭: {}", a);
                        }
                        break;
                    }
                    continue;
                }
            };

            let mut buf = vec![0u8; 8192];
            let n = match stream.read(&mut buf).await {
                Ok(n) if n > 0 => n,
                _ => continue,
            };

            let request = String::from_utf8_lossy(&buf[..n]);
            let first_line = request.lines().next().unwrap_or("");

            let Some(path_and_query) = first_line.strip_prefix("GET ").and_then(|s| {
                s.strip_suffix(" HTTP/1.1")
                    .or_else(|| s.strip_suffix(" HTTP/1.0"))
            }) else {
                let _ = stream
                    .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                continue;
            };

            match process_portal_callback(&ctx, path_and_query).await {
                CallbackAction::Redirect(location) => {
                    let response = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        location
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                }
                CallbackAction::Complete(result) => {
                    let html = match &result {
                        PortalCallbackResult::Error(msg) => render_error_html(msg),
                        _ => render_success_html(),
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        html.len(),
                        html
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;

                    if let Some(sender) = tx.lock().take() {
                        let _ = sender.send(result);
                    }
                    let _ = shutdown_tx.send(true);
                    break;
                }
                CallbackAction::Ignore => {
                    let _ = stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
                CallbackAction::NotFound => {
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            }
        }
    });
}

/// 处理单次 Portal / IdP 回调 URL 的状态机（供本地监听器和远程手动粘贴共用）
pub async fn process_portal_callback(
    ctx: &PortalCallbackContext,
    path_and_query: &str,
) -> CallbackAction {
    let (path, query) = match path_and_query.find('?') {
        Some(idx) => (&path_and_query[..idx], &path_and_query[idx + 1..]),
        None => (path_and_query, ""),
    };

    if path != "/oauth/callback" && path != "/signin/callback" {
        return CallbackAction::NotFound;
    }

    let params = parse_query_string(query);
    let get = |k: &str| params.get(k).map(|s| s.trim()).unwrap_or("");

    // ── Leg-2 回调：已处于外部 IdP 或 AWS IdC 第二段授权中 ───────────────────
    if path == "/oauth/callback" {
        let current_leg2 = ctx.leg2.lock().clone();
        if let Some(leg2) = current_leg2 {
            let state = get("state");
            if state.is_empty() || state != leg2.state() {
                return CallbackAction::Ignore;
            }
            let err_param = get("error");
            if !err_param.is_empty() {
                let desc = get("error_description");
                let msg = if desc.is_empty() {
                    format!("企业 SSO 授权失败: {}", err_param)
                } else {
                    format!("企业 SSO 授权失败: {} ({})", err_param, desc)
                };
                return CallbackAction::Complete(PortalCallbackResult::Error(msg));
            }
            let code = get("code");
            if code.is_empty() {
                return CallbackAction::Ignore;
            }
            return match leg2 {
                Leg2State::ExternalIdp {
                    code_verifier,
                    token_endpoint,
                    issuer_url,
                    client_id,
                    scopes,
                    redirect_uri,
                    region,
                    ..
                } => CallbackAction::Complete(PortalCallbackResult::ExternalIdp {
                    code: code.to_string(),
                    code_verifier,
                    token_endpoint,
                    issuer_url,
                    client_id,
                    scopes,
                    redirect_uri,
                    region,
                }),
                Leg2State::AwsIdc {
                    code_verifier,
                    client_id,
                    client_secret,
                    token_endpoint,
                    start_url,
                    region,
                    redirect_uri,
                    ..
                } => CallbackAction::Complete(PortalCallbackResult::AwsIdc {
                    code: code.to_string(),
                    code_verifier,
                    client_id,
                    client_secret,
                    token_endpoint,
                    start_url,
                    region,
                    redirect_uri,
                }),
            };
        }
    }

    let login_option = get("login_option");
    let issuer_url = get("issuer_url");
    let code = get("code");

    // ── Organization Leg-1：AWS IAM Identity Center（login_option=awsidc）─────
    if path != "/oauth/callback"
        && code.is_empty()
        && login_option.eq_ignore_ascii_case("awsidc")
    {
        if ctx.leg2.lock().is_some() {
            return CallbackAction::Ignore;
        }
        if issuer_url.is_empty() || !issuer_url.starts_with("https://") {
            return CallbackAction::Complete(PortalCallbackResult::Error(
                "AWS IAM Identity Center 回调缺少有效的 issuer_url".to_string(),
            ));
        }
        let region = {
            let r = get("idc_region");
            if !r.is_empty() {
                r.to_string()
            } else {
                let r2 = get("region");
                if !r2.is_empty() {
                    r2.to_string()
                } else {
                    "us-east-1".to_string()
                }
            }
        };
        let redirect_uri = format!("http://127.0.0.1:{}/oauth/callback", ctx.port);
        let reg = match idc::register_auth_code_client(
            &region,
            issuer_url,
            &redirect_uri,
            &ctx.config,
            ctx.proxy.as_ref(),
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                return CallbackAction::Complete(PortalCallbackResult::Error(format!(
                    "AWS IAM Identity Center 客户端注册失败: {}",
                    e
                )));
            }
        };

        let (code_verifier, code_challenge) = generate_pkce();
        let state2 = uuid::Uuid::new_v4().to_string();
        let authorize_url = idc::build_auth_code_authorize_url(
            &region,
            reg.authorization_endpoint.as_deref(),
            &reg.client_id,
            &redirect_uri,
            &state2,
            &code_challenge,
        );

        let mut guard = ctx.leg2.lock();
        if guard.is_some() {
            return CallbackAction::Ignore;
        }
        *guard = Some(Leg2State::AwsIdc {
            state: state2,
            code_verifier,
            client_id: reg.client_id,
            client_secret: reg.client_secret,
            token_endpoint: reg.token_endpoint,
            start_url: issuer_url.to_string(),
            region,
            redirect_uri,
        });
        return CallbackAction::Redirect(authorize_url);
    }

    // ── Organization Leg-1：外部 IdP（Entra ID / Okta，工作邮箱或 Start URL）──
    if path != "/oauth/callback"
        && code.is_empty()
        && (login_option.eq_ignore_ascii_case("external_idp") || !issuer_url.is_empty())
    {
        if ctx.leg2.lock().is_some() {
            return CallbackAction::Ignore;
        }
        let client_id = get("client_id");
        let scopes = get("scopes");
        let login_hint = get("login_hint");
        let region = {
            let r = get("idc_region");
            if !r.is_empty() {
                Some(r.to_string())
            } else {
                let r2 = get("region");
                (!r2.is_empty()).then(|| r2.to_string())
            }
        };
        if issuer_url.is_empty() || client_id.is_empty() {
            return CallbackAction::Complete(PortalCallbackResult::Error(
                "企业 SSO 回调缺少 issuer_url 或 client_id".to_string(),
            ));
        }

        let (auth_endpoint, token_endpoint) =
            match oidc_discover(issuer_url, &ctx.config, ctx.proxy.as_ref()).await {
                Ok(endpoints) => endpoints,
                Err(e) => {
                    return CallbackAction::Complete(PortalCallbackResult::Error(format!(
                        "企业 SSO OIDC 发现失败: {}",
                        e
                    )));
                }
            };

        let (code_verifier, code_challenge) = generate_pkce();
        let state2 = uuid::Uuid::new_v4().to_string();
        let redirect_uri = format!("http://localhost:{}/oauth/callback", ctx.port);
        let authorize_url = build_external_idp_authorize_url(
            &auth_endpoint,
            client_id,
            &redirect_uri,
            scopes,
            &code_challenge,
            &state2,
            login_hint,
        );

        let mut guard = ctx.leg2.lock();
        if guard.is_some() {
            return CallbackAction::Ignore;
        }
        *guard = Some(Leg2State::ExternalIdp {
            state: state2,
            code_verifier,
            token_endpoint,
            issuer_url: issuer_url.to_string(),
            client_id: client_id.to_string(),
            scopes: scopes.to_string(),
            redirect_uri,
            region,
        });
        return CallbackAction::Redirect(authorize_url);
    }

    // ── Social Leg-1（Google / GitHub）────────────────────────────────────────
    let err_param = get("error");
    if code.is_empty() && err_param.is_empty() {
        return CallbackAction::Ignore;
    }

    let state = get("state");
    if !ctx.expected_social_state.is_empty() && state != ctx.expected_social_state {
        return CallbackAction::Ignore;
    }

    if !err_param.is_empty() {
        let desc = get("error_description");
        let msg = if desc.is_empty() {
            err_param.to_string()
        } else {
            format!("{} ({})", err_param, desc)
        };
        return CallbackAction::Complete(PortalCallbackResult::Error(msg));
    }

    CallbackAction::Complete(PortalCallbackResult::Social {
        code: code.to_string(),
        login_option: login_option.to_string(),
        path: path.to_string(),
        state: state.to_string(),
    })
}

fn render_success_html() -> String {
    "<html><head><meta charset='utf-8'><title>登录成功</title></head><body style='font-family:sans-serif;text-align:center;padding:60px'><h2>&#10003; 登录成功</h2><p>Token 已更新，请返回 Kiro Admin UI。</p><p style='color:#888;font-size:13px'>此标签页可以关闭。</p></body></html>".to_string()
}

fn render_error_html(error_msg: &str) -> String {
    let escaped = error_msg
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!(
        "<html><head><meta charset='utf-8'><title>登录失败</title></head><body style='font-family:sans-serif;text-align:center;padding:60px'><h2>&#10007; 登录失败</h2><p>{}</p><p style='color:#888;font-size:13px'>请关闭此标签页并重试。</p></body></html>",
        escaped
    )
}

/// 通过 `{issuer_url}/.well-known/openid-configuration` 发现外部 IdP 的授权与令牌端点。
///
/// 禁用重定向，并要求 issuer、authorization_endpoint、token_endpoint 均通过允许列表校验
/// 且属于同一 IdP 家族（防 SSRF 与跨 IdP 重定向）。
pub async fn oidc_discover(
    issuer_url: &str,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<(String, String)> {
    let issuer_family = external_idp_endpoint_family(issuer_url)
        .map_err(|e| anyhow::anyhow!("issuer_url 被拒绝: {}", e))?;

    let doc_url = format!(
        "{}/.well-known/openid-configuration",
        issuer_url.trim().trim_end_matches('/')
    );
    let client = build_client_no_redirect(proxy, 30, config.tls_backend)?;
    let resp = client
        .get(&doc_url)
        .header("Accept", "application/json")
        .send()
        .await?;

    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("OIDC discovery 请求失败 (HTTP {})", status.as_u16());
    }

    #[derive(serde::Deserialize)]
    struct OidcDiscoveryDoc {
        #[serde(default)]
        authorization_endpoint: String,
        #[serde(default)]
        token_endpoint: String,
    }

    let doc: OidcDiscoveryDoc = resp
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("解析 OIDC discovery 文档失败: {}", e))?;

    if doc.authorization_endpoint.is_empty() || doc.token_endpoint.is_empty() {
        anyhow::bail!("OIDC discovery 文档缺少 authorization_endpoint 或 token_endpoint");
    }

    let auth_family = external_idp_endpoint_family(&doc.authorization_endpoint)
        .map_err(|e| anyhow::anyhow!("authorization_endpoint 被拒绝: {}", e))?;
    let token_family = external_idp_endpoint_family(&doc.token_endpoint)
        .map_err(|e| anyhow::anyhow!("token_endpoint 被拒绝: {}", e))?;
    if auth_family != issuer_family || token_family != issuer_family {
        anyhow::bail!("OIDC discovery 返回的端点与 issuer 不属于同一 IdP 家族");
    }

    Ok((doc.authorization_endpoint, doc.token_endpoint))
}

/// 构建外部 IdP 的 OAuth2 Authorization Code + PKCE 授权 URL
pub fn build_external_idp_authorize_url(
    auth_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    scopes: &str,
    code_challenge: &str,
    state: &str,
    login_hint: &str,
) -> String {
    let mut url = format!(
        "{}?client_id={}&response_type=code&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&response_mode=query&state={}",
        auth_endpoint,
        urlencoding::encode(client_id),
        urlencoding::encode(redirect_uri),
        urlencoding::encode(scopes),
        urlencoding::encode(code_challenge),
        urlencoding::encode(state),
    );
    if !login_hint.trim().is_empty() {
        url.push_str("&login_hint=");
        url.push_str(&urlencoding::encode(login_hint.trim()));
    }
    url
}

/// 用外部 IdP 授权码换取 access_token + refresh_token（标准 OAuth2 公共客户端 PKCE）
pub async fn exchange_external_idp_code(
    token_endpoint: &str,
    client_id: &str,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    scopes: &str,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<ExternalIdpTokenResponse> {
    external_idp_endpoint_family(token_endpoint)
        .map_err(|e| anyhow::anyhow!("External IdP token_endpoint 被拒绝: {}", e))?;

    let client = build_client(proxy, 30, config.tls_backend)?;
    let mut form: Vec<(&str, &str)> = vec![
        ("client_id", client_id),
        ("grant_type", "authorization_code"),
        ("code", code.trim()),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
    ];
    if !scopes.trim().is_empty() {
        form.push(("scope", scopes.trim()));
    }

    let resp = client
        .post(token_endpoint)
        .header("Accept", "application/json")
        .form(&form)
        .send()
        .await?;

    let status = resp.status();
    if !status.is_success() {
        let body_text = resp.text().await.unwrap_or_default();
        anyhow::bail!("External IdP token 交换失败 {}: {}", status, body_text);
    }

    let data = resp
        .json::<ExternalIdpTokenResponse>()
        .await
        .map_err(|e| anyhow::anyhow!("解析 External IdP token 响应失败: {}", e))?;
    if data.access_token.is_empty() {
        anyhow::bail!("External IdP token 响应缺少 access_token");
    }
    Ok(data)
}

/// 从未验签的 JWT access_token 中尽力提取用户邮箱（仅用于展示/备注，不用于鉴权）
pub fn extract_email_from_jwt(access_token: &str) -> Option<String> {
    let payload_b64 = access_token.trim().split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(payload_b64))
        .ok()?;

    #[derive(serde::Deserialize)]
    struct JwtClaims {
        #[serde(default)]
        email: Option<String>,
        #[serde(default)]
        preferred_username: Option<String>,
        #[serde(default)]
        upn: Option<String>,
        #[serde(default)]
        unique_name: Option<String>,
    }

    let claims: JwtClaims = serde_json::from_slice(&bytes).ok()?;
    [
        claims.email,
        claims.preferred_username,
        claims.upn,
        claims.unique_name,
    ]
    .into_iter()
    .flatten()
    .map(|s| s.trim().to_string())
    .find(|s| !s.is_empty())
}

/// 根据外部 IdP issuer URL 推断展示用 provider 名称
pub fn external_idp_provider_for(issuer_url: &str) -> &'static str {
    let lower = issuer_url.to_ascii_lowercase();
    if lower.contains("okta") {
        "Okta"
    } else {
        "AzureAD"
    }
}

/// 生成 PKCE code_verifier 和 code_challenge
pub fn generate_pkce() -> (String, String) {
    // 32 字节随机数作为 verifier（与 IDE crypto.randomBytes(32).toString("base64url") 等价）
    let mut bytes = [0u8; 32];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = fastrand::u8(..).wrapping_add(i as u8);
    }
    let uuid_bytes = uuid::Uuid::new_v4().as_bytes().to_owned();
    for (i, b) in bytes.iter_mut().enumerate() {
        *b ^= uuid_bytes[i % 16];
    }

    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);

    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let digest = hasher.finalize();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);

    (verifier, challenge)
}

/// 构建供用户在浏览器中访问的 portal URL
pub fn build_portal_url(state: &str, code_challenge: &str, redirect_uri: &str) -> String {
    let params = format!(
        "state={}&code_challenge={}&code_challenge_method=S256&redirect_uri={}&redirect_from=KiroIDE",
        urlencoding::encode(state),
        urlencoding::encode(code_challenge),
        urlencoding::encode(redirect_uri),
    );
    format!("{}/signin?{}", KIRO_PORTAL_URL, params)
}

/// 简易 query string 解析（不依赖 url crate）
fn parse_query_string(query: &str) -> std::collections::HashMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| {
            let mut iter = pair.splitn(2, '=');
            let key = iter.next()?.to_string();
            let val = iter
                .next()
                .map(|v| {
                    // 简单的 percent-decode（处理 %XX 和 + 号）
                    let with_space = v.replace('+', " ");
                    urlencoding::decode(&with_space)
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| with_space)
                })
                .unwrap_or_default();
            Some((key, val))
        })
        .collect()
}

/// 用 authorization code 换取 access_token + refresh_token（Social 登录）
pub async fn exchange_code_for_token(
    auth_endpoint: &str,
    code: &str,
    code_verifier: &str,
    full_redirect_uri: &str,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<SocialCreateTokenResponse> {
    let url = format!("{}/oauth/token", auth_endpoint);
    let client = build_client(proxy, 30, config.tls_backend)?;

    let body = SocialCreateTokenRequest {
        code: code.to_string(),
        code_verifier: code_verifier.to_string(),
        redirect_uri: full_redirect_uri.to_string(),
        invitation_code: None,
    };

    let kiro_version = &config.kiro_version;
    let user_agent = format!("KiroIDE-{}", kiro_version);

    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("User-Agent", &user_agent)
        .header("host", auth_endpoint.trim_start_matches("https://"))
        .json(&body)
        .send()
        .await?;

    let status = resp.status();
    if !status.is_success() {
        let body_text = resp.text().await.unwrap_or_default();
        anyhow::bail!("Social token 交换失败 {}: {}", status, body_text);
    }

    resp.json::<SocialCreateTokenResponse>()
        .await
        .map_err(|e| anyhow::anyhow!("解析 Social token 响应失败: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx(expected_social_state: &str) -> PortalCallbackContext {
        PortalCallbackContext {
            port: 3128,
            expected_social_state: expected_social_state.to_string(),
            leg2: Arc::new(Mutex::new(None)),
            config: Config::default(),
            proxy: None,
        }
    }

    #[tokio::test]
    async fn test_social_callback_and_state_mismatch() {
        let ctx = test_ctx("s1");

        // 不匹配的 state 应被忽略，不消耗会话
        assert!(matches!(
            process_portal_callback(&ctx, "/oauth/callback?code=abc&state=wrong&login_option=google").await,
            CallbackAction::Ignore
        ));

        // 匹配的 state 正常完成 Social 回调
        match process_portal_callback(&ctx, "/oauth/callback?code=abc&state=s1&login_option=google").await {
            CallbackAction::Complete(PortalCallbackResult::Social {
                code,
                login_option,
                path,
                state,
            }) => {
                assert_eq!(code, "abc");
                assert_eq!(login_option, "google");
                assert_eq!(path, "/oauth/callback");
                assert_eq!(state, "s1");
            }
            other => panic!("unexpected action: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_external_idp_leg2_completion_and_single_shot_guard() {
        let ctx = test_ctx("s1");
        *ctx.leg2.lock() = Some(Leg2State::ExternalIdp {
            state: "leg2-state".to_string(),
            code_verifier: "v2".to_string(),
            token_endpoint: "https://login.microsoftonline.com/t/oauth2/v2.0/token".to_string(),
            issuer_url: "https://login.microsoftonline.com/t/v2.0".to_string(),
            client_id: "cid".to_string(),
            scopes: "offline_access".to_string(),
            redirect_uri: "http://localhost:3128/oauth/callback".to_string(),
            region: Some("eu-central-1".to_string()),
        });

        // leg-2 进行中时重复 leg-1 应被忽略
        assert!(matches!(
            process_portal_callback(
                &ctx,
                "/signin/callback?login_option=external_idp&issuer_url=https://login.microsoftonline.com/t/v2.0&client_id=cid"
            )
            .await,
            CallbackAction::Ignore
        ));

        // leg-2 state 不匹配应被忽略
        assert!(matches!(
            process_portal_callback(&ctx, "/oauth/callback?code=c2&state=bad").await,
            CallbackAction::Ignore
        ));

        // leg-2 state 匹配时返回 ExternalIdp 结果
        match process_portal_callback(&ctx, "/oauth/callback?code=c2&state=leg2-state").await {
            CallbackAction::Complete(PortalCallbackResult::ExternalIdp {
                code,
                code_verifier,
                client_id,
                region,
                ..
            }) => {
                assert_eq!(code, "c2");
                assert_eq!(code_verifier, "v2");
                assert_eq!(client_id, "cid");
                assert_eq!(region.as_deref(), Some("eu-central-1"));
            }
            other => panic!("unexpected action: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_external_idp_leg1_rejects_disallowed_issuer() {
        let ctx = test_ctx("s1");
        match process_portal_callback(
            &ctx,
            "/signin/callback?login_option=external_idp&issuer_url=https://evil.example.com&client_id=cid",
        )
        .await
        {
            CallbackAction::Complete(PortalCallbackResult::Error(msg)) => {
                assert!(msg.contains("不允许") || msg.contains("不在允许列表"));
            }
            other => panic!("expected error, got {:?}", other),
        }
    }

    #[test]
    fn test_extract_email_from_jwt() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"preferred_username":"alice@corp.example"}"#);
        let jwt = format!("eyJhbGciOiJSUzI1NiJ9.{}.sig", payload);
        assert_eq!(
            extract_email_from_jwt(&jwt).as_deref(),
            Some("alice@corp.example")
        );
    }

    #[test]
    fn test_build_external_idp_authorize_url_includes_login_hint() {
        let url = build_external_idp_authorize_url(
            "https://login.microsoftonline.com/t/oauth2/v2.0/authorize",
            "cid",
            "http://localhost:3128/oauth/callback",
            "offline_access openid",
            "chal",
            "st",
            "alice@corp.example",
        );
        assert!(url.contains("client_id=cid"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("code_challenge=chal"));
        assert!(url.contains("login_hint=alice%40corp.example"));
    }
}
