#[cfg(feature = "alertmanager")]
use crate::alertmanager::{self, AlertManagerWebhook};
use crate::buildinfo;
use crate::metrics::RateLimiter;
use crate::modem::{self, BoxType, Error as ModemError, SendOutcome, SendPolicy, SortType}; // Import modem module and alias Error
use crate::types::{RESULT_HEADER, RESULT_NOT_SENT};
#[cfg(feature = "alertmanager")]
use axum::extract::Path;
use axum::http::StatusCode; // For HTTP status codes
use axum::response::Html;
use axum::{
    Json, Router,
    extract::{Query, State},
    routing::{get, post},
};
use metrics::{counter, gauge};
use metrics_exporter_prometheus::PrometheusHandle;
use serde::{Deserialize, Serialize};
#[cfg(feature = "alertmanager")]
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;

#[cfg(feature = "server")]
use axum_server::Handle;
#[cfg(feature = "server")]
use axum_server::tls_rustls::RustlsConfig;
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};

/// How often to probe modem/SIM health. Frequent enough to catch a failure
/// the same evening, cheap enough to be irrelevant: two local HTTP calls.
const MODEM_HEALTH_INTERVAL_SECS: u64 = 300;

#[derive(Debug, Deserialize, Serialize)]
pub struct SendSmsRequest {
    pub to: String,
    pub message: String,
    /// Optional client name for per-client rate limiting
    #[serde(default)]
    pub client: Option<String>,
}

pub struct ServerConfig {
    pub modem_url: String,
    pub prometheus_handle: PrometheusHandle,
    pub rate_limiter: RateLimiter,
    #[cfg(feature = "alertmanager")]
    pub alert_phone_number: Option<String>,
    #[cfg(feature = "alertmanager")]
    pub alert_receivers: HashMap<String, String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// Port for HTTP to HTTPS redirect (only used when TLS is enabled)
    pub http_redirect_port: Option<u16>,
    /// Hostname to use for HTTPS redirects (defaults to request Host header)
    pub redirect_host: Option<String>,
    /// Whether to log sensitive data (phone numbers, message content)
    pub log_sensitive: bool,
    /// Interval in seconds for polling new SMS messages (0 to disable)
    pub poll_interval: u64,
    /// Account balance tracking, `None` when not configured.
    pub balance: Option<crate::balance::BalanceConfig>,
    /// Effective command-line flags, shown on `/flags`.
    pub flags: Vec<Flag>,
}

/// One command-line flag as resolved at startup, for the `/flags` page.
///
/// Sensitive values are masked before they get here, so this is safe to
/// render as-is.
#[derive(Clone, Debug, Serialize)]
pub struct Flag {
    /// The flag as typed, e.g. `--hourly-limit`.
    pub name: String,
    /// The value, `None` when the flag is unset and has no default.
    pub value: Option<String>,
    /// Where the value came from: "command line", "env SMSER_...", "default",
    /// or "unset".
    pub source: String,
}

#[derive(Clone)]
struct AppState {
    modem_url: String,
    send_policy: SendPolicy,
    rate_limiter: RateLimiter,
    prometheus_handle: PrometheusHandle,
    #[cfg(feature = "alertmanager")]
    alert_phone_number: Option<String>,
    #[cfg(feature = "alertmanager")]
    alert_receivers: HashMap<String, String>,
    start_time: Instant,
    tls_enabled: bool,
    log_sensitive: bool,
    /// Result of the most recent modem health probe. `None` before the first
    /// probe completes, or when the modem could not be reached.
    modem_health: Arc<RwLock<Option<modem::ModemHealth>>>,
    /// Balance configuration and the last value parsed, for the status page.
    balance: Option<Arc<BalanceState>>,
    flags: Arc<Vec<Flag>>,
}

/// Shared balance state.
///
/// `observed` holds the last balance parsed together with the moment the
/// *reply it came from* was first seen. It is not refreshed when the same
/// message is re-parsed on a later poll, so the status page reports the age of
/// the figure rather than the age of the last read.
struct BalanceState {
    config: crate::balance::BalanceConfig,
    observed: RwLock<Option<(crate::balance::ParsedBalance, f64)>>,
    parse_failures: std::sync::atomic::AtomicU64,
}

use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::sync::oneshot; // New import
use tokio::sync::watch;

/// Names the crypto provider, as the process-wide default may lack the
/// post-quantum key exchange.
fn load_tls_config(
    cert: &std::path::Path,
    key: &std::path::Path,
) -> Result<RustlsConfig, Box<dyn std::error::Error>> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

    let certs = CertificateDer::pem_file_iter(cert)?.collect::<Result<Vec<_>, _>>()?;
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, PrivateKeyDer::from_pem_file(key)?)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(RustlsConfig::from_config(Arc::new(config)))
}

pub async fn start_server(
    listener: TcpListener,
    shutdown_signal: oneshot::Receiver<()>,
    config: ServerConfig,
) {
    let start_time = Instant::now();
    let start_timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();

    // Set the start time metric
    gauge!("smser_start_time_seconds").set(start_timestamp);

    // Set the version info metric
    gauge!("smser_version_info", "version" => buildinfo::version(), "git_hash" => buildinfo::git_hash()).set(1.0);

    let tls_enabled = config.tls_cert.is_some() && config.tls_key.is_some();
    let modem_health: Arc<RwLock<Option<modem::ModemHealth>>> = Arc::new(RwLock::new(None));
    let balance_state: Option<Arc<BalanceState>> = config.balance.clone().map(|c| {
        // Export it from the start, so that increase() sees the first failure.
        counter!("smser_balance_parse_failures_total").increment(0);
        Arc::new(BalanceState {
            config: c,
            observed: RwLock::new(None),
            parse_failures: std::sync::atomic::AtomicU64::new(0),
        })
    });
    let send_policy = SendPolicy::default();
    let app_state = AppState {
        modem_url: config.modem_url.clone(),
        send_policy: send_policy.clone(),
        rate_limiter: config.rate_limiter,
        prometheus_handle: config.prometheus_handle,
        #[cfg(feature = "alertmanager")]
        alert_phone_number: config.alert_phone_number,
        #[cfg(feature = "alertmanager")]
        alert_receivers: config.alert_receivers,
        start_time,
        tls_enabled,
        log_sensitive: config.log_sensitive,
        modem_health: modem_health.clone(),
        balance: balance_state.clone(),
        flags: Arc::new(config.flags),
    };

    let app = Router::new()
        .route("/", get(handler))
        .route("/send-sms", post(send_sms_handler))
        .route("/get-sms", get(get_sms_handler))
        .route("/metrics", get(metrics_handler))
        .route("/status", get(status_handler))
        .route("/statusz", get(status_handler))
        .route("/flags", get(flags_handler))
        .route("/health", get(health_handler))
        .route("/health/modem", get(modem_health_handler));

    #[cfg(feature = "alertmanager")]
    let app = app
        .route("/alertmanager", post(alertmanager_handler))
        .route("/alertmanager/:name", post(alertmanager_named_handler));

    let app = app.layer(TraceLayer::new_for_http()).with_state(app_state); // Pass state to the router

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal.await.ok();
        let _ = shutdown_tx.send(true);
    });

    // Start SMS polling task if enabled
    if config.poll_interval > 0 {
        let poll_modem_url = config.modem_url.clone();
        let poll_interval_secs = config.poll_interval;
        let log_sensitive = config.log_sensitive;
        let poll_balance = balance_state.clone();
        let mut poll_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut seen = SeenMessages::default();
            let mut consecutive_errors: u32 = 0;
            let mut next_delay_secs = poll_interval_secs;

            loop {
                tokio::select! {
                    _ = poll_shutdown_rx.changed() => {
                        if *poll_shutdown_rx.borrow() {
                            info!("SMS polling stopped");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(next_delay_secs)) => {
                        info!("Polling for new SMS messages...");
                        match poll_sms(&poll_modem_url, log_sensitive, &mut seen, poll_balance.as_ref()).await {
                            Ok((count, logged)) => {
                                consecutive_errors = 0;
                                next_delay_secs = poll_interval_secs;
                                if logged > 0 {
                                    info!("SMS poll complete, {} messages in inbox ({} new)", count, logged);
                                } else {
                                    info!("SMS poll complete, {} messages in inbox", count);
                                }
                            }
                            Err(e) => {
                                consecutive_errors = consecutive_errors.saturating_add(1);
                                let backoff_multiplier = 2u64.saturating_pow(consecutive_errors.min(6));
                                let max_backoff_secs = 3600u64;
                                next_delay_secs = poll_interval_secs
                                    .saturating_mul(backoff_multiplier)
                                    .min(max_backoff_secs);
                                error!("SMS poll failed: {} (retry in {}s)", e, next_delay_secs);
                            }
                        }
                    }
                }
            }
        });
    }

    // Scheduled balance request.
    //
    // Deliberately does NOT go through the rate limiter. The limiter exists to
    // stop a runaway loop burning credit; this task sends one message per
    // configured interval from a fixed timer, so it cannot run away. More
    // importantly, the balance check is what warns that credit is running out --
    // having it suppressed because alerts had already consumed the quota would
    // defeat its purpose at exactly the moment it matters.
    //
    // It is still counted in smser_sms_sent_total, so accounting of what left
    // the modem stays honest, plus its own counter.
    if let Some(state) = balance_state.clone().filter(|s| s.config.is_active()) {
        {
            let bal_modem_url = config.modem_url.clone();
            let bal_policy = send_policy.clone();
            let log_sensitive = config.log_sensitive;
            let mut bal_shutdown_rx = shutdown_rx.clone();
            tokio::spawn(async move {
                let cfg = &state.config;
                let to = cfg.request_to.clone().expect("is_active checked above");
                let shown_to = mask_sensitive(&to, log_sensitive);
                // Small initial delay so a restart loop cannot send repeatedly.
                let mut delay = std::time::Duration::from_secs(60);
                let mut just_started = true;
                loop {
                    tokio::select! {
                        _ = bal_shutdown_rx.changed() => {
                            if *bal_shutdown_rx.borrow() {
                                info!("Balance request task stopped");
                                break;
                            }
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                    // A restart must not cost a message if the last reply is recent.
                    if std::mem::take(&mut just_started) {
                        delay = balance_request_wait(&bal_modem_url, cfg).await;
                        if !delay.is_zero() {
                            info!(
                                "Last balance reply is recent, next request in {}",
                                format_uptime(delay)
                            );
                            continue;
                        }
                    }
                    delay = cfg.interval;
                    match send_and_count(&bal_modem_url, &to, &cfg.request_text, &bal_policy).await
                    {
                        Ok(outcome) => {
                            match outcome {
                                SendOutcome::Sent => {
                                    info!(
                                        "Balance request sent to {} for {}",
                                        shown_to, cfg.provider
                                    )
                                }
                                SendOutcome::Unconfirmed => warn!(
                                    "Balance request to {} for {} handed to the modem, \
                                     but not confirmed as sent",
                                    shown_to, cfg.provider
                                ),
                            }
                            // It may have gone out, so count it either way.
                            crate::balance::record_request_sent();
                        }
                        Err(e) => warn!("Balance request failed to send: {}", e),
                    }
                }
            });
        }
    }

    // Modem health probe.
    //
    // Independent of SMS traffic on purpose: a send only happens when an alert
    // fires, which can be weeks apart, so without this a modem that has
    // silently stopped working is only discovered at the moment it is needed.
    // This is exactly how a PIN-locked SIM went unnoticed for eight days.
    {
        let health_modem_url = config.modem_url.clone();
        let health_state = modem_health.clone();
        let mut health_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let interval = std::time::Duration::from_secs(MODEM_HEALTH_INTERVAL_SECS);
            let mut last_sim_ready: Option<bool> = None;
            loop {
                match modem::get_modem_health(&health_modem_url).await {
                    Ok(health) => {
                        crate::metrics::record_modem_health(Some(&health));
                        *health_state.write().await = Some(health.clone());
                        // Log transitions only; a healthy modem should be quiet.
                        if last_sim_ready != Some(health.sim_ready()) {
                            if health.sim_ready() {
                                info!(
                                    "Modem SIM ready (state {}, signal {} bars)",
                                    health.sim_state, health.signal_bars
                                );
                            } else {
                                warn!(
                                    "Modem SIM not usable: state {} (257 ready, 260 PIN required, 261 PUK required)",
                                    health.sim_state
                                );
                            }
                            last_sim_ready = Some(health.sim_ready());
                        }
                    }
                    Err(e) => {
                        crate::metrics::record_modem_health(None);
                        *health_state.write().await = None;
                        if last_sim_ready != Some(false) {
                            warn!("Modem health probe failed: {}", e);
                            last_sim_ready = Some(false);
                        }
                    }
                }

                tokio::select! {
                    _ = health_shutdown_rx.changed() => {
                        if *health_shutdown_rx.borrow() {
                            info!("Modem health probe stopped");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(interval) => {}
                }
            }
        });
    }

    // run it
    let addr = listener.local_addr().unwrap();
    println!("listening on {}", addr);

    if let (Some(cert), Some(key)) = (config.tls_cert, config.tls_key) {
        let tls_config =
            load_tls_config(&cert, &key).expect("Failed to load TLS certificate and key");

        // Start HTTP redirect server if configured
        if let Some(http_port) = config.http_redirect_port {
            let https_port = addr.port();
            let redirect_host = config.redirect_host.clone();
            tokio::spawn(async move {
                let redirect_app = Router::new().fallback(move |req: axum::extract::Request| {
                    let redirect_host = redirect_host.clone();
                    async move {
                        let host = if let Some(ref canonical_host) = redirect_host {
                            canonical_host.as_str()
                        } else {
                            let req_host = req
                                .headers()
                                .get("host")
                                .and_then(|h| h.to_str().ok())
                                .unwrap_or("localhost");
                            // Remove port from host if present
                            req_host.split(':').next().unwrap_or(req_host)
                        };
                        let path = req
                            .uri()
                            .path_and_query()
                            .map(|p| p.as_str())
                            .unwrap_or("/");
                        let redirect_url = format!("https://{}:{}{}", host, https_port, path);
                        axum::response::Redirect::permanent(&redirect_url)
                    }
                });
                let redirect_addr = std::net::SocketAddr::from(([0, 0, 0, 0], http_port));
                let redirect_listener = tokio::net::TcpListener::bind(&redirect_addr)
                    .await
                    .expect("Failed to bind HTTP redirect port");
                println!(
                    "HTTP redirect listening on {} -> HTTPS port {}",
                    http_port, https_port
                );
                axum::serve(redirect_listener, redirect_app).await.unwrap();
            });
        }

        let handle = Handle::new();
        let handle_clone = handle.clone();
        let mut tls_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            tls_shutdown_rx.changed().await.ok();
            handle_clone.graceful_shutdown(Some(std::time::Duration::from_secs(10)));
        });

        axum_server::from_tcp_rustls(listener.into_std().unwrap(), tls_config)
            .handle(handle)
            .serve(app.into_make_service())
            .await
            .unwrap();
    } else {
        let mut http_shutdown_rx = shutdown_rx.clone();
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                http_shutdown_rx.changed().await.ok();
            })
            .await
            .unwrap();
    }
}

/// Render a unix timestamp as an age, e.g. "3h 12m ago".
fn format_age(ts: f64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let age = now - ts;
    if age < 0.0 {
        return "just now".to_string();
    }
    format_uptime(std::time::Duration::from_secs_f64(age)) + " ago"
}

/// Hide a phone number on the web pages and in logs unless `--log-sensitive` is on,
/// matching what `/flags` does for the same values.
fn mask_sensitive(s: &str, log_sensitive: bool) -> &str {
    if log_sensitive { s } else { "(hidden)" }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Human-readable modem state for the web pages.
///
/// Returns (bootstrap colour, short label, detail). `None` means the modem was
/// unreachable at the last probe, which is distinct from a reachable modem
/// reporting an unusable SIM.
fn describe_modem(health: Option<&modem::ModemHealth>) -> (&'static str, String, String) {
    match health {
        None => (
            "danger",
            "Modem unreachable".to_string(),
            "The modem HTTP API did not answer the last health probe.".to_string(),
        ),
        Some(h) if !h.sim_ready() => {
            let reason = match h.sim_state {
                255 => "no SIM detected",
                256 => "CPIN error",
                260 => "SIM PIN required",
                261 => "SIM PUK required",
                _ => "SIM not usable",
            };
            (
                "danger",
                format!("SIM not ready: {}", reason),
                format!(
                    "State {}. SMS alerting and 4G failover are both unavailable.",
                    h.sim_state
                ),
            )
        }
        Some(h) if !h.has_signal() => (
            "warning",
            "No signal".to_string(),
            "SIM is ready but the modem is not registered on a network.".to_string(),
        ),
        Some(h) => (
            "success",
            format!("SIM ready, {} bars", h.signal_bars),
            format!("State {}, signal {}/5.", h.sim_state, h.signal_bars),
        ),
    }
}

async fn handler(State(state): State<AppState>) -> Html<String> {
    counter!("smser_http_requests_total", "endpoint" => "/").increment(1);
    let (modem_colour, modem_label, modem_detail) =
        describe_modem(state.modem_health.read().await.as_ref());
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>smser - SMS Gateway</title>
    <link href="https://cdn.jsdelivr.net/npm/bootstrap@5.3.0/dist/css/bootstrap.min.css" rel="stylesheet">
    <style>
        body {{ background-color: #f8f9fa; }}
        .container {{ max-width: 800px; margin-top: 2rem; }}
        .msg-card {{ margin-bottom: 1rem; }}
        .date {{ font-size: 0.85rem; color: #6c757d; }}
    </style>
</head>
<body>
    <nav class="navbar navbar-dark bg-dark mb-4">
        <div class="container-fluid">
            <span class="navbar-brand mb-0 h1">smser Gateway</span>
            <div class="d-flex align-items-center">
                <span class="badge text-bg-{} me-2" title="{}">Modem: {}</span>
                <span class="badge text-bg-secondary me-2">{}</span>
                <a href="{}" class="btn btn-outline-info btn-sm me-2" target="_blank">GitHub</a>
                <a href="/status" class="btn btn-outline-light btn-sm me-2">Status</a>
                <a href="/metrics" class="btn btn-outline-light btn-sm">Metrics</a>
            </div>
        </div>
    </nav>

    <div class="container">
        <div class="row">
            <div class="col-md-12">
                <div class="card shadow-sm mb-4">
                    <div class="card-header bg-primary text-white">
                        <h5 class="card-title mb-0">Send SMS</h5>
                    </div>
                    <div class="card-body">
                        <form id="sendForm">
                            <div class="mb-3">
                                <label for="to" class="form-label">Destination Number</label>
                                <input type="text" class="form-control" id="to" placeholder="+44..." required>
                            </div>
                            <div class="mb-3">
                                <label for="message" class="form-label">Message</label>
                                <textarea class="form-control" id="message" rows="3" required></textarea>
                            </div>
                            <button type="submit" class="btn btn-primary" id="sendBtn">Send Message</button>
                        </form>
                        <div id="sendAlert" class="mt-3 d-none alert"></div>
                    </div>
                </div>
            </div>
        </div>

        <div class="row">
            <div class="col-md-12">
                <div class="card shadow-sm">
                    <div class="card-header d-flex justify-content-between align-items-center">
                        <div class="d-flex align-items-center gap-2">
                            <h5 class="card-title mb-0">Recent Messages</h5>
                            <span id="messagesLastRefresh" class="text-muted small"></span>
                        </div>
                        <button class="btn btn-sm btn-secondary" onclick="fetchMessages()">Refresh</button>
                    </div>
                    <div class="card-body">
                        <div id="messagesList">
                            <div class="text-center p-4">Loading messages...</div>
                        </div>
                    </div>
                </div>
            </div>
        </div>
    </div>

    <script>
        function setLastRefreshLabel() {{
            const label = document.getElementById('messagesLastRefresh');
            const now = new Date();
            label.textContent = `Last refresh: ${{now.toISOString()}}`;
        }}

        // Messages come from outside: only ever insert them as text.
        function element(tag, className, content) {{
            const el = document.createElement(tag);
            el.className = className;
            if (Array.isArray(content)) el.append(...content);
            else el.textContent = content;
            return el;
        }}

        async function fetchMessages() {{
            const list = document.getElementById('messagesList');
            try {{
                const response = await fetch('/get-sms?count=10');
                if (!response.ok) throw new Error(await response.text());
                const data = await response.json();

                if (data.status === 'success' && data.messages) {{
                    setLastRefreshLabel();
                    if (data.messages.length === 0) {{
                        list.replaceChildren(element('div', 'text-center p-4', 'No messages found.'));
                        return;
                    }}

                    list.replaceChildren(...data.messages.map(msg =>
                        element('div', 'card msg-card border-0 border-bottom', [
                            element('div', 'card-body px-0', [
                                element('div', 'd-flex justify-content-between align-items-start', [
                                    element('h6', 'mb-1', msg.Phone),
                                    element('span', 'date', msg.Date),
                                ]),
                                element('p', 'card-text mb-0', msg.Content),
                            ]),
                        ])));
                }} else {{
                    throw new Error(data.message || 'Failed to load');
                }}
            }} catch (e) {{
                setLastRefreshLabel();
                list.replaceChildren(element('div', 'alert alert-danger', `Error: ${{e.message}}`));
            }}
        }}

        document.getElementById('sendForm').addEventListener('submit', async (e) => {{
            e.preventDefault();
            const btn = document.getElementById('sendBtn');
            const alert = document.getElementById('sendAlert');
            const to = document.getElementById('to').value;
            const message = document.getElementById('message').value;

            btn.disabled = true;
            alert.className = 'mt-3 d-none alert';

            try {{
                const response = await fetch('/send-sms', {{
                    method: 'POST',
                    headers: {{ 'Content-Type': 'application/json' }},
                    body: JSON.stringify({{ to, message, client: 'webclient' }})
                }});
                const data = await response.json();

                alert.className = `mt-3 alert alert-${{data.status === 'success' ? 'success' : 'danger'}}`;
                alert.innerText = data.message || (data.status === 'success' ? 'Sent!' : 'Failed');
                alert.classList.remove('d-none');

                if (data.status === 'success') {{
                    document.getElementById('message').value = '';
                }}
            }} catch (e) {{
                alert.className = 'mt-3 alert alert-danger';
                alert.innerText = 'Network error.';
                alert.classList.remove('d-none');
            }} finally {{
                btn.disabled = false;
            }}
        }});

        // Initial load
        fetchMessages();
    </script>
</body>
</html>"#,
        modem_colour,
        html_escape(&modem_detail),
        html_escape(&modem_label),
        html_escape(&buildinfo::version_full()),
        html_escape(buildinfo::repository())
    );
    Html(html.to_string())
}

/// The calling code of an international number, such as `+44`. National numbers
/// do not say which country they belong to, so they are `unknown`.
fn extract_country_code(phone: &str) -> String {
    let phone: String = phone
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '+')
        .collect();
    let Some(number) = phone.strip_prefix('+').or_else(|| phone.strip_prefix("00")) else {
        return "unknown".to_string();
    };
    // Calling codes are prefix-free. All that are not listed have three digits.
    let length = match number.as_bytes() {
        [b'1' | b'7', ..] => 1,
        [b'2', b'0' | b'7', ..]
        | [b'3', b'0'..=b'4' | b'6' | b'9', ..]
        | [b'4', b'0' | b'1' | b'3'..=b'9', ..]
        | [b'5', b'1'..=b'8', ..]
        | [b'6', b'0'..=b'6', ..]
        | [b'8', b'1' | b'2' | b'4' | b'6', ..]
        | [b'9', b'0'..=b'5' | b'8', ..] => 2,
        [b'2'..=b'9', ..] => 3,
        _ => return "unknown".to_string(),
    };
    match number.get(..length) {
        Some(code) => format!("+{}", code),
        None => "unknown".to_string(),
    }
}

/// Liveness: answers whenever the process is serving requests.
///
/// Deliberately independent of the modem. Deploys use this to decide whether
/// to roll back, and a new binary cannot fix a SIM or signal problem; modem
/// state is exported as metrics and served on `/health/modem` instead.
async fn health_handler() -> &'static str {
    counter!("smser_http_requests_total", "endpoint" => "/health").increment(1);
    "OK"
}

/// Whether SMS can currently be sent: 200 when the SIM is ready and the modem
/// is registered on a network, 503 otherwise.
///
/// Serves the result of the background probe rather than querying the modem,
/// so it can be up to `MODEM_HEALTH_INTERVAL_SECS` stale.
async fn modem_health_handler(State(state): State<AppState>) -> (StatusCode, String) {
    counter!("smser_http_requests_total", "endpoint" => "/health/modem").increment(1);
    modem_health_response(state.modem_health.read().await.as_ref())
}

fn modem_health_response(health: Option<&modem::ModemHealth>) -> (StatusCode, String) {
    let (colour, label, detail) = describe_modem(health);
    if colour == "success" {
        (StatusCode::OK, format!("OK: {}\n", label))
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("UNHEALTHY: {}. {}\n", label, detail),
        )
    }
}

async fn metrics_handler(State(state): State<AppState>) -> String {
    counter!("smser_http_requests_total", "endpoint" => "/metrics").increment(1);
    state.rate_limiter.publish_usage();
    state.prometheus_handle.render()
}

async fn status_handler(State(state): State<AppState>) -> Html<String> {
    counter!("smser_http_requests_total", "endpoint" => "/status").increment(1);
    let status = state.rate_limiter.get_status();
    let client_status = state.rate_limiter.get_client_status();
    let uptime = state.start_time.elapsed();
    let uptime_str = format_uptime(uptime);

    // Build client limits HTML
    let client_limits_html = if client_status.is_empty() {
        String::from("<p>No per-client limits configured</p>")
    } else {
        let mut html = String::from(
            r#"<table style="width: 100%; border-collapse: collapse;">
            <tr style="border-bottom: 1px solid #ddd;">
                <th style="text-align: left; padding: 0.5rem;">Client</th>
                <th style="text-align: right; padding: 0.5rem;">Hourly</th>
                <th style="text-align: right; padding: 0.5rem;">Daily</th>
            </tr>"#,
        );
        for cs in &client_status {
            html.push_str(&format!(
                r#"<tr style="border-bottom: 1px solid #eee;">
                <td style="padding: 0.5rem;">{}</td>
                <td style="text-align: right; padding: 0.5rem;">{} / {}</td>
                <td style="text-align: right; padding: 0.5rem;">{} / {}</td>
            </tr>"#,
                html_escape(&cs.name),
                cs.hourly_usage,
                cs.hourly_limit,
                cs.daily_usage,
                cs.daily_limit
            ));
        }
        html.push_str("</table>");
        html
    };

    // Build alert recipient HTML (only if alertmanager feature is enabled)
    #[cfg(feature = "alertmanager")]
    let alert_html = {
        let mut html = match &state.alert_phone_number {
            Some(phone) => format!(
                r#"<div class="stat"><span class="label">Alert Recipient:</span> {}</div>"#,
                html_escape(mask_sensitive(phone, state.log_sensitive))
            ),
            None => String::from(
                r#"<div class="stat"><span class="label">Alert Recipient:</span> <em>Not configured</em></div>"#,
            ),
        };
        if !state.alert_receivers.is_empty() {
            let mut names: Vec<_> = state.alert_receivers.keys().collect();
            names.sort();
            for name in names {
                let phone = &state.alert_receivers[name];
                html.push_str(&format!(
                    r#"<div class="stat"><span class="label">Alert Receiver '{}':</span> {}</div>"#,
                    html_escape(name),
                    html_escape(mask_sensitive(phone, state.log_sensitive))
                ));
            }
        }
        html
    };
    #[cfg(not(feature = "alertmanager"))]
    let alert_html = String::new();

    let (modem_colour, modem_label, modem_detail) =
        describe_modem(state.modem_health.read().await.as_ref());
    // Colour matches the badge on the root page so the two agree at a glance.
    let modem_status = format!(
        r#"<span style="color: {}">{}</span> <span style="color: #6c757d">&mdash; {}</span>"#,
        match modem_colour {
            "success" => "#198754",
            "warning" => "#fd7e14",
            _ => "#dc3545",
        },
        html_escape(&modem_label),
        html_escape(&modem_detail),
    );

    // Omitted entirely when balance tracking is not configured, rather than
    // shown as an empty or "n/a" row.
    let balance_row = match state.balance.as_ref() {
        None => String::new(),
        Some(bal) => {
            let cfg = &bal.config;
            let snapshot = bal
                .observed
                .read()
                .await
                .as_ref()
                .map(|(p, ts)| (p.value, *ts));
            let failures = bal
                .parse_failures
                .load(std::sync::atomic::Ordering::Relaxed);
            let mode = if cfg.is_active() {
                format!("every {} day(s)", cfg.interval.as_secs() / 86_400)
            } else {
                "passive".to_string()
            };
            let value = match snapshot {
                Some((v, ts)) => format!(
                    r#"<span style="color: {}">{:.2} {}</span> <span style="color: #6c757d">&mdash; {}, updated {}</span>"#,
                    // Colour is a hint only; the number and age are the signal.
                    if v < 2.0 {
                        "#dc3545"
                    } else if v < 5.0 {
                        "#fd7e14"
                    } else {
                        "#198754"
                    },
                    v,
                    html_escape(&cfg.currency),
                    html_escape(&mode),
                    format_age(ts),
                ),
                None => format!(
                    r#"<span style="color: #6c757d">no balance parsed yet &mdash; {}, watching {}</span>"#,
                    html_escape(&mode),
                    html_escape(mask_sensitive(&cfg.from, state.log_sensitive)),
                ),
            };
            let warn = if failures > 0 {
                format!(
                    r#" <span style="color: #fd7e14">({} unparsed message(s))</span>"#,
                    failures
                )
            } else {
                String::new()
            };
            format!(
                r#"        <div class="stat"><span class="label">Balance ({}):</span> {}{}</div>"#,
                html_escape(&cfg.provider),
                value,
                warn
            )
        }
    };

    let tls_status = if state.tls_enabled {
        "Enabled"
    } else {
        "Disabled"
    };

    let html = format!(
        r#"<!DOCTYPE html>
<html>
<head>
    <title>SMS Server Status</title>
    <style>
        body {{ font-family: sans-serif; margin: 2rem; background: #f5f5f5; }}
        h1 {{ color: #333; }}
        .card {{ background: white; border: 1px solid #ddd; padding: 1rem; border-radius: 4px; margin-bottom: 1rem; }}
        .stat {{ margin: 0.5rem 0; }}
        .label {{ font-weight: bold; }}
        h2 {{ margin-top: 0; color: #555; font-size: 1.1rem; }}
    </style>
</head>
<body>
    <h1>SMS Server Status</h1>
    <div class="card">
        <h2>Configuration</h2>
        <div class="stat"><span class="label">Version:</span> {version}{dirty_note}</div>
        <div class="stat"><span class="label">Modem URL:</span> {modem_url}</div>
        <div class="stat"><span class="label">SIM / Signal:</span> {modem_status}</div>
        {balance_row}
        <div class="stat"><span class="label">TLS:</span> {tls_status}</div>
        {alert_html}
        <div class="stat"><a href="/flags">All flags</a></div>
    </div>
    <div class="card">
        <h2>Status</h2>
        <div class="stat"><span class="label">Uptime:</span> {uptime}</div>
    </div>
    <div class="card">
        <h2>Global Rate Limits</h2>
        <div class="stat"><span class="label">Hourly Usage:</span> {hourly_usage} / {hourly_limit}</div>
        <div class="stat"><span class="label">Daily Usage:</span> {daily_usage} / {daily_limit}</div>
    </div>
    <div class="card">
        <h2>Per-Client Rate Limits</h2>
        {client_limits_html}
    </div>
</body>
</html>"#,
        version = html_escape(&buildinfo::version_full()),
        dirty_note = if buildinfo::is_dirty() {
            // The commit hash alone would misrepresent what is running.
            " (built from a modified working tree)"
        } else {
            ""
        },
        modem_url = html_escape(&state.modem_url),
        modem_status = modem_status,
        balance_row = balance_row,
        tls_status = tls_status,
        alert_html = alert_html,
        uptime = uptime_str,
        hourly_usage = status.hourly_usage,
        hourly_limit = status.hourly_limit,
        daily_usage = status.daily_usage,
        daily_limit = status.daily_limit,
        client_limits_html = client_limits_html
    );
    Html(html)
}

#[derive(Debug, Deserialize)]
struct FlagsQuery {
    #[serde(default)]
    format: Option<String>,
}

async fn flags_handler(
    State(state): State<AppState>,
    Query(query): Query<FlagsQuery>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    counter!("smser_http_requests_total", "endpoint" => "/flags").increment(1);

    if query.format.as_deref() == Some("json") {
        return Json(state.flags.as_ref()).into_response();
    }

    let mut rows = String::new();
    for flag in state.flags.iter() {
        let value = match &flag.value {
            Some(v) => format!("<code>{}</code>", html_escape(v)),
            None => r#"<em style="color: #6c757d">unset</em>"#.to_string(),
        };
        rows.push_str(&format!(
            r#"<tr style="border-bottom: 1px solid #eee;">
                <td style="padding: 0.5rem;"><code>{}</code></td>
                <td style="padding: 0.5rem;">{}</td>
                <td style="padding: 0.5rem; color: #6c757d;">{}</td>
            </tr>"#,
            html_escape(&flag.name),
            value,
            html_escape(&flag.source),
        ));
    }

    let html = format!(
        r#"<!DOCTYPE html>
<html>
<head>
    <title>SMS Server Flags</title>
    <style>
        body {{ font-family: sans-serif; margin: 2rem; background: #f5f5f5; }}
        h1 {{ color: #333; }}
        .card {{ background: white; border: 1px solid #ddd; padding: 1rem; border-radius: 4px; margin-bottom: 1rem; }}
    </style>
</head>
<body>
    <h1>SMS Server Flags</h1>
    <div class="card">
        <table style="width: 100%; border-collapse: collapse;">
            <tr style="border-bottom: 1px solid #ddd;">
                <th style="text-align: left; padding: 0.5rem;">Flag</th>
                <th style="text-align: left; padding: 0.5rem;">Value</th>
                <th style="text-align: left; padding: 0.5rem;">Source</th>
            </tr>
            {rows}
        </table>
    </div>
    <p><a href="/status">Status</a> &middot; <a href="/flags?format=json">JSON</a></p>
</body>
</html>"#,
        rows = rows
    );
    Html(html).into_response()
}

fn format_uptime(duration: std::time::Duration) -> String {
    let total_secs = duration.as_secs();
    let days = total_secs / 86400;
    let hours = (total_secs % 86400) / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;

    if days > 0 {
        format!("{}d {}h {}m {}s", days, hours, minutes, seconds)
    } else if hours > 0 {
        format!("{}h {}m {}s", hours, minutes, seconds)
    } else if minutes > 0 {
        format!("{}m {}s", minutes, seconds)
    } else {
        format!("{}s", seconds)
    }
}

/// Sends an SMS, waits for the modem's verdict, and updates the counters.
///
/// Every path that sends goes through here, so `smser_sms_failed_total` covers
/// anything that did not go out, whatever the reason.
async fn send_and_count(
    modem_url: &str,
    to: &str,
    message: &str,
    policy: &SendPolicy,
) -> Result<SendOutcome, ModemError> {
    let report = modem::send_sms_confirmed(modem_url, to, message, policy).await;
    match &report.result {
        Ok(SendOutcome::Sent) => {
            counter!("smser_sms_sent_total").increment(1);
            counter!("smser_sms_country_total", "country_code" => extract_country_code(to))
                .increment(1);
        }
        Ok(SendOutcome::Unconfirmed) => counter!("smser_sms_unconfirmed_total").increment(1),
        Err(_) => counter!("smser_sms_failed_total").increment(1),
    }
    counter!("smser_sms_retries_total").increment(u64::from(report.attempts.saturating_sub(1)));
    report.result
}

fn unconfirmed_response() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "unconfirmed",
        "message": "The modem did not confirm whether the SMS was sent. Do not retry automatically"
    }))
}

/// Alertmanager retries 5xx but drops an alert on 4xx, so a message the modem
/// refused or could not send must be a server error. Most refusals are about
/// the modem's state (busy, session expired), not about the request.
fn send_error_status(e: &ModemError) -> StatusCode {
    match e {
        ModemError::ModemError { .. } | ModemError::SendFailed { .. } => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// An error reply that marks the SMS as certainly not sent, see [`RESULT_HEADER`].
type NotSent = (StatusCode, [(&'static str, &'static str); 1], String);

fn not_sent(status: StatusCode, message: String) -> NotSent {
    (status, [(RESULT_HEADER, RESULT_NOT_SENT)], message)
}

async fn send_sms_handler(
    State(state): State<AppState>,
    Json(payload): Json<SendSmsRequest>,
) -> Result<Json<serde_json::Value>, NotSent> {
    counter!("smser_http_requests_total", "endpoint" => "/send-sms").increment(1);

    if state.log_sensitive {
        info!(
            "Received request to send SMS to {} (client: {:?}): {:?}",
            payload.to, payload.client, payload.message
        );
    } else {
        info!(
            "Received request to send SMS (client: {:?})",
            payload.client
        );
    }

    // Before the rate limit, so that a useless request costs no quota.
    if payload.to.trim().is_empty() || payload.message.trim().is_empty() {
        return Err(not_sent(
            StatusCode::BAD_REQUEST,
            "\"to\" and \"message\" must not be empty".to_string(),
        ));
    }

    // Check rate limit
    if let Err(e) = state
        .rate_limiter
        .check_and_increment(payload.client.as_deref())
    {
        error!("Rate limit exceeded: {}", e);
        return Err(not_sent(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Rate limit exceeded: {}", e),
        ));
    }

    match send_and_count(
        &state.modem_url,
        &payload.to,
        &payload.message,
        &state.send_policy,
    )
    .await
    {
        Ok(SendOutcome::Unconfirmed) => Ok(unconfirmed_response()),
        Ok(SendOutcome::Sent) => {
            if state.log_sensitive {
                info!(
                    "SMS sent successfully to {} (client: {})",
                    payload.to,
                    payload.client.as_deref().unwrap_or("none")
                );
            } else {
                info!(
                    "SMS sent successfully (client: {})",
                    payload.client.as_deref().unwrap_or("none")
                );
            }
            Ok(Json(
                serde_json::json!({"status": "success", "message": "SMS sent successfully!"}),
            ))
        }
        Err(e) => {
            error!("Error sending SMS: {}", e);
            let status = send_error_status(&e);
            Err(not_sent(status, format!("Failed to send SMS: {}", e)))
        }
    }
}

#[cfg(feature = "alertmanager")]
async fn alertmanager_handler(
    State(state): State<AppState>,
    Json(payload): Json<AlertManagerWebhook>,
) -> Result<Json<serde_json::Value>, NotSent> {
    counter!("smser_http_requests_total", "endpoint" => "/alertmanager").increment(1);

    info!(
        "Received alert from Alert Manager: status={}",
        payload.status
    );

    let to = match &state.alert_phone_number {
        Some(phone) => phone,
        None => {
            error!("Alert Manager webhook received but no alert_phone_number configured");
            return Err(not_sent(
                StatusCode::BAD_REQUEST,
                "Alert phone number not configured".to_string(),
            ));
        }
    };

    let message = alertmanager::format_alert_message(&payload);

    // Check rate limit (use "alertmanager" as client name for per-client limits)
    if let Err(e) = state.rate_limiter.check_and_increment(Some("alertmanager")) {
        error!("Rate limit exceeded for alert SMS: {}", e);
        return Err(not_sent(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Rate limit exceeded: {}", e),
        ));
    }

    match send_and_count(&state.modem_url, to, &message, &state.send_policy).await {
        Ok(SendOutcome::Unconfirmed) => Ok(unconfirmed_response()),
        Ok(SendOutcome::Sent) => {
            if state.log_sensitive {
                info!("Alert SMS sent successfully to {}: {:?}", to, message);
            } else {
                info!("Alert SMS sent successfully");
            }
            Ok(Json(
                serde_json::json!({"status": "success", "message": "Alert SMS sent successfully!"}),
            ))
        }
        Err(e) => {
            error!("Error sending alert SMS: {}", e);
            let status = send_error_status(&e);
            Err(not_sent(status, format!("Failed to send alert SMS: {}", e)))
        }
    }
}

#[cfg(feature = "alertmanager")]
async fn alertmanager_named_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(payload): Json<AlertManagerWebhook>,
) -> Result<Json<serde_json::Value>, NotSent> {
    counter!("smser_http_requests_total", "endpoint" => "/alertmanager", "receiver" => name.clone())
        .increment(1);

    info!(
        "Received alert from Alert Manager for receiver '{}': status={}",
        name, payload.status
    );

    let to = match state.alert_receivers.get(&name) {
        Some(phone) => phone,
        None => {
            error!(
                "Alert Manager webhook received for unknown receiver '{}'",
                name
            );
            return Err(not_sent(
                StatusCode::NOT_FOUND,
                format!("Unknown alert receiver '{}'", name),
            ));
        }
    };

    let message = alertmanager::format_alert_message(&payload);

    // Check rate limit (use "alertmanager:<name>" as client name for per-receiver limits)
    let client_name = format!("alertmanager:{}", name);
    if let Err(e) = state.rate_limiter.check_and_increment(Some(&client_name)) {
        error!(
            "Rate limit exceeded for alert SMS (receiver '{}'): {}",
            name, e
        );
        return Err(not_sent(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Rate limit exceeded: {}", e),
        ));
    }

    match send_and_count(&state.modem_url, to, &message, &state.send_policy).await {
        Ok(SendOutcome::Unconfirmed) => Ok(unconfirmed_response()),
        Ok(SendOutcome::Sent) => {
            if state.log_sensitive {
                info!(
                    "Alert SMS sent successfully to {} (receiver '{}'): {:?}",
                    to, name, message
                );
            } else {
                info!("Alert SMS sent successfully (receiver '{}')", name);
            }
            Ok(Json(
                serde_json::json!({"status": "success", "message": "Alert SMS sent successfully!"}),
            ))
        }
        Err(e) => {
            error!("Error sending alert SMS (receiver '{}'): {}", name, e);
            let status = send_error_status(&e);
            Err(not_sent(status, format!("Failed to send alert SMS: {}", e)))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct GetSmsRequest {
    #[serde(default = "default_count")]
    count: u32,
    #[serde(default)]
    ascending: bool,
    #[serde(default)]
    unread_preferred: bool,
    #[serde(default = "default_box_type")]
    box_type: BoxType,
    #[serde(default = "default_sort_type")]
    sort_by: SortType,
}

fn default_count() -> u32 {
    20
}
fn default_box_type() -> BoxType {
    BoxType::LocalInbox
}
fn default_sort_type() -> SortType {
    SortType::Date
}

async fn get_sms_handler(
    State(state): State<AppState>,
    Query(params): Query<GetSmsRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    counter!("smser_http_requests_total", "endpoint" => "/get-sms").increment(1);

    let (session_id, token) = match modem::get_session_info(&state.modem_url).await {
        Ok((s, t)) => (s, t),
        Err(e) => {
            error!("Error getting session info: {}", e);
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get session info: {}", e),
            ));
        }
    };

    let sms_params = modem::SmsListParams {
        page_index: 1,
        box_type: params.box_type,
        sort_type: params.sort_by,
        read_count: params.count,
        ascending: params.ascending,
        unread_preferred: params.unread_preferred,
    };

    match modem::get_sms_list(&state.modem_url, &session_id, &token, sms_params).await {
        Ok(response) => Ok(Json(
            serde_json::json!({"status": "success", "messages": response.messages.message}),
        )),
        Err(e) => {
            error!("Error receiving SMS: {}", e);
            let status = match e {
                ModemError::ModemError {
                    code: _,
                    message: _,
                } => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            Err((status, format!("Failed to get SMS list: {}", e)))
        }
    }
}

const POLL_PAGE_SIZE: u32 = 20;
/// Enough for the 500 messages an E3372 can store.
const POLL_MAX_PAGES: i32 = 25;

/// Identifies a message. The date is there because an index might be used again.
type MessageKey = (i32, String);

fn message_key(msg: &modem::SmsMessage) -> MessageKey {
    (msg.index, msg.date.clone())
}

/// What earlier polls have already dealt with.
#[derive(Default)]
struct SeenMessages {
    /// The inbox at the last complete scan, plus what incomplete ones found since.
    keys: HashSet<MessageKey>,
    /// Whether any scan was complete yet. Until then, a message that is not in
    /// `keys` may be an old one.
    scanned: bool,
}

/// Reads one page of the inbox, newest messages first.
async fn read_inbox_page(
    modem_url: &str,
    page_index: i32,
) -> Result<Vec<modem::SmsMessage>, ModemError> {
    let (session_id, token) = modem::get_session_info(modem_url).await?;
    let params = modem::SmsListParams {
        page_index,
        box_type: BoxType::LocalInbox,
        sort_type: SortType::Date,
        read_count: POLL_PAGE_SIZE,
        ascending: false,
        unread_preferred: true,
    };
    let page = modem::get_sms_list(modem_url, &session_id, &token, params).await?;
    Ok(page.messages.message)
}

/// Reads the whole inbox, page by page. If a page fails, returns the messages
/// before it together with the error.
async fn read_inbox(modem_url: &str) -> (Vec<modem::SmsMessage>, Result<(), ModemError>) {
    let mut keys = HashSet::new();
    let mut messages = Vec::new();
    for page_index in 1..=POLL_MAX_PAGES {
        let page = match read_inbox_page(modem_url, page_index).await {
            Ok(page) => page,
            Err(e) => return (messages, Err(e)),
        };
        let is_last = page.len() < POLL_PAGE_SIZE as usize;
        // A message that arrives in between moves others to the next page.
        messages.extend(page.into_iter().filter(|m| keys.insert(message_key(m))));
        if is_last {
            break;
        }
    }
    (messages, Ok(()))
}

/// How long the first balance request after a start can wait, judging by the
/// last reply in the inbox. Zero if the inbox does not tell.
async fn balance_request_wait(
    modem_url: &str,
    config: &crate::balance::BalanceConfig,
) -> std::time::Duration {
    let (messages, scan) = read_inbox(modem_url).await;
    if let Err(e) = scan {
        warn!("Could not read the whole inbox for the last balance: {}", e);
    }
    let last = crate::balance::latest_balance(config, &messages);
    crate::balance::wait_until_due(
        last.as_ref().map(|b| b.message_date.as_str()),
        crate::balance::now_unix(),
        config.interval,
    )
}

/// Poll the modem for SMS messages and log them.
///
/// Returns the number of messages in the inbox and how many new ones were
/// logged. If only part of the inbox could be read, that part is still dealt
/// with before the error is returned, so that one bad old message cannot hide
/// the new ones.
async fn poll_sms(
    modem_url: &str,
    log_sensitive: bool,
    seen: &mut SeenMessages,
    balance: Option<&Arc<BalanceState>>,
) -> Result<(usize, usize), ModemError> {
    let (messages, scan) = read_inbox(modem_url).await;
    let is_new = |msg: &modem::SmsMessage| !seen.keys.contains(&message_key(msg));

    let mut logged_count = 0usize;
    for msg in &messages {
        if msg.smstat == modem::SmsStat::Unread && is_new(msg) {
            logged_count += 1;
            if log_sensitive {
                info!(
                    "New SMS from {}: {}",
                    msg.phone,
                    msg.content.chars().take(50).collect::<String>()
                );
            } else {
                info!("New unread SMS received");
            }
        }
    }

    // Passive balance parse. Runs over the whole inbox rather than only new
    // messages, so a restart recovers the last known balance from history
    // instead of waiting for the next provider reply -- which may be a week.
    if let Some(state) = balance {
        let cfg = &state.config;
        let mut observed = state.observed.write().await;

        // Act only on a newer reply. The inbox is re-parsed every poll, so
        // comparing message dates is what separates "the provider answered
        // again" from "the same message is still sitting there". An older one
        // turns up when the newest is deleted, and must not replace it.
        if let Some(parsed) = crate::balance::latest_balance(cfg, &messages)
            && observed
                .as_ref()
                .is_none_or(|(prev, _)| parsed.message_date > prev.message_date)
        {
            crate::balance::record_balance(cfg, &parsed);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            *observed = Some((parsed, now));
        }

        // Count each malformed reply once, when it first shows up. Until the
        // first complete scan it may be an old one, so leave out those that a
        // valid reply has since superseded.
        let superseded = match &*observed {
            Some((balance, _)) if !seen.scanned => Some(balance.message_date.as_str()),
            _ => None,
        };
        let new_messages = messages.iter().filter(|m| is_new(m));
        for m in crate::balance::malformed_replies(cfg, new_messages, superseded) {
            state
                .parse_failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::balance::record_parse_failure(cfg, &m.content, log_sensitive);
        }
    }

    let keys = messages.iter().map(message_key);
    if let Err(e) = scan {
        seen.keys.extend(keys);
        return Err(e);
    }
    seen.keys = keys.collect();
    seen.scanned = true;
    gauge!("smser_sms_stored").set(messages.len() as f64);
    Ok((messages.len(), logged_count))
}

#[cfg(test)]
mod tests {
    use crate::modem::send_tests::{FakeModem, TO, fast_policy};

    #[tokio::test]
    async fn test_send_and_count() {
        let handle = setup_metrics();
        crate::metrics::update_limits_metrics(100, 1000);
        // Other tests share the recorder but never get as far as these two.
        let value = |name: &str| -> u64 {
            let text = handle.render();
            let line = text.lines().find(|l| l.starts_with(&format!("{name} ")));
            line.unwrap().rsplit(' ').next().unwrap().parse().unwrap()
        };
        let retries = value("smser_sms_retries_total");
        let unconfirmed = value("smser_sms_unconfirmed_total");

        let (url, _) = FakeModem::start(&["failed", "sent"]).await;
        assert!(send_and_count(&url, TO, "hi", &fast_policy()).await.is_ok());
        assert_eq!(value("smser_sms_retries_total"), retries + 1);

        // The retry counts even though the sequence then breaks off.
        let (url, _) = FakeModem::start(&["failed", "failed", "no session"]).await;
        assert!(
            send_and_count(&url, TO, "hi", &fast_policy())
                .await
                .is_err()
        );
        assert_eq!(value("smser_sms_retries_total"), retries + 2);

        let (url, _) = FakeModem::start(&["pending"]).await;
        assert!(send_and_count(&url, TO, "hi", &fast_policy()).await.is_ok());
        assert_eq!(value("smser_sms_unconfirmed_total"), unconfirmed + 1);

        let (url, _) = FakeModem::start(&["failed"]).await;
        let failed = value("smser_sms_failed_total");
        let err = send_and_count(&url, TO, "hi", &fast_policy())
            .await
            .unwrap_err();
        assert!(value("smser_sms_failed_total") > failed);
        // Alertmanager only retries 5xx.
        assert_eq!(send_error_status(&err), StatusCode::BAD_GATEWAY);
        for code in [100004, 113018, 125002, 125003] {
            let message = String::new();
            let err = ModemError::ModemError { code, message };
            assert_eq!(send_error_status(&err), StatusCode::BAD_GATEWAY);
        }
    }

    type Inbox = Arc<std::sync::Mutex<Vec<(i32, String, String)>>>;

    /// A modem with only an inbox: index, date and content, newest first. A page
    /// with a message `broken` cannot be read.
    async fn inbox_modem() -> (String, Inbox) {
        async fn list(State(inbox): State<Inbox>, body: String) -> String {
            let number = |tag: &str| -> usize {
                let rest = body.split(&format!("<{tag}>")).nth(1).unwrap();
                rest.split('<').next().unwrap().parse().unwrap()
            };
            let size = number("ReadCount");
            let skip = (number("PageIndex") - 1) * size;
            let inbox = inbox.lock().unwrap();
            if inbox.iter().skip(skip).take(size).any(|m| m.2 == "broken") {
                return "<response>".to_string();
            }
            let page: Vec<String> = inbox
                .iter()
                .skip(skip)
                .take(size)
                .map(|(index, date, content)| {
                    format!(
                        "<Message><Smstat>0</Smstat><Index>{index}</Index>\
                         <Phone>+447950014111</Phone><Content>{content}</Content>\
                         <Date>{date}</Date><Sca></Sca><SaveType>4</SaveType>\
                         <Priority>0</Priority><SmsType>1</SmsType></Message>"
                    )
                })
                .collect();
            format!(
                "<response><Count>{}</Count><Messages>{}</Messages></response>",
                page.len(),
                page.concat()
            )
        }
        let inbox = Inbox::default();
        let session = "<response><SesInfo>SessionID=s</SesInfo><TokInfo>t</TokInfo></response>";
        let app = Router::new()
            .route(
                "/api/webserver/SesTokInfo",
                get(move || async move { session }),
            )
            .route("/api/sms/sms-list", post(list))
            .with_state(inbox.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, inbox)
    }

    fn sms(index: i32, content: &str) -> (i32, String, String) {
        let date = format!("2026-12-01 00:{:02}:{:02}", index / 60, index % 60);
        (index, date, content.to_string())
    }

    #[tokio::test]
    async fn test_poll_reads_all_pages() {
        let (url, inbox) = inbox_modem().await;
        let mut seen = SeenMessages::default();
        for size in [0, 19, 20, 45] {
            *inbox.lock().unwrap() = (0..size).rev().map(|i| sms(i, "hi")).collect();
            let (count, _) = poll_sms(&url, false, &mut seen, None).await.unwrap();
            assert_eq!(count, size as usize);
        }
        // Nothing new, then one with a lower index, as after a modem reset.
        let (_, logged) = poll_sms(&url, false, &mut seen, None).await.unwrap();
        assert_eq!(logged, 0);
        let newest = (0, "2026-12-02 00:00:00".to_string(), "hi".to_string());
        inbox.lock().unwrap().insert(0, newest);
        let result = poll_sms(&url, false, &mut seen, None).await.unwrap();
        assert_eq!(result, (46, 1));
    }

    fn balance_state() -> Arc<BalanceState> {
        Arc::new(BalanceState {
            config: crate::balance::BalanceConfig {
                from: "7950014111".to_string(),
                pattern: regex::Regex::new("£([0-9.]+)").unwrap(),
                provider: "test".to_string(),
                currency: "GBP".to_string(),
                request_to: None,
                request_text: String::new(),
                interval: Duration::from_secs(1),
            },
            observed: RwLock::new(None),
            parse_failures: Default::default(),
        })
    }

    async fn balance_and_failures(state: &BalanceState) -> (Option<f64>, u64) {
        let observed = state.observed.read().await;
        let value = observed.as_ref().map(|(b, _)| b.value);
        let failures = &state.parse_failures;
        (value, failures.load(std::sync::atomic::Ordering::Relaxed))
    }

    #[tokio::test]
    async fn test_poll_uses_the_pages_before_a_broken_one() {
        let (url, inbox) = inbox_modem().await;
        let bal = balance_state();
        let mut seen = SeenMessages::default();
        // Page one has a fresh balance and a newer malformed reply. Page two has
        // the broken message and an old malformed reply.
        let messages = |broken: &str| -> Vec<_> {
            (0..25)
                .rev()
                .map(|i| match i {
                    24 | 1 => sms(i, "bad"),
                    3 => sms(i, broken),
                    _ => sms(i, "£5"),
                })
                .collect()
        };

        *inbox.lock().unwrap() = messages("broken");
        for _ in 0..2 {
            let result = poll_sms(&url, false, &mut seen, Some(&bal)).await;
            assert!(result.is_err());
            assert_eq!(balance_and_failures(&bal).await, (Some(5.0), 1));
            assert_eq!((seen.keys.len(), seen.scanned), (20, false));
        }

        // Recovered: only page two is new, and its malformed reply is outdated.
        *inbox.lock().unwrap() = messages("£5");
        let result = poll_sms(&url, false, &mut seen, Some(&bal)).await;
        assert_eq!(result.unwrap(), (25, 5));
        assert_eq!(balance_and_failures(&bal).await, (Some(5.0), 1));

        // It breaks again while a message arrives. Page two is not forgotten.
        *inbox.lock().unwrap() = messages("broken");
        inbox.lock().unwrap().insert(0, sms(25, "£4"));
        let result = poll_sms(&url, false, &mut seen, Some(&bal)).await;
        assert!(result.is_err());
        assert_eq!(balance_and_failures(&bal).await, (Some(4.0), 1));
        assert_eq!((seen.keys.len(), seen.scanned), (26, true));

        // Not even page one: nothing changes.
        inbox.lock().unwrap()[0] = sms(25, "broken");
        let result = poll_sms(&url, false, &mut seen, Some(&bal)).await;
        assert!(result.is_err());
        assert_eq!(balance_and_failures(&bal).await, (Some(4.0), 1));
        assert_eq!(seen.keys.len(), 26);

        *inbox.lock().unwrap() = messages("£5");
        inbox.lock().unwrap().insert(0, sms(25, "£4"));
        let result = poll_sms(&url, false, &mut seen, Some(&bal)).await;
        assert_eq!(result.unwrap(), (26, 0));
        assert_eq!(balance_and_failures(&bal).await, (Some(4.0), 1));
    }

    #[tokio::test]
    async fn test_restart_waits_if_the_last_balance_is_recent() {
        let (url, inbox) = inbox_modem().await;
        let week = Duration::from_secs(7 * 86_400);
        let mut config = balance_state().config.clone();
        config.interval = week;
        let dated = |index: i32, days_ago: i64, content: &str| {
            let date = time::OffsetDateTime::now_utc() - time::Duration::days(days_ago);
            let (h, m, s) = date.to_hms();
            let date = format!("{} {h:02}:{m:02}:{s:02}", date.date());
            (index, date, content.to_string())
        };

        assert!(balance_request_wait(&url, &config).await.is_zero());
        *inbox.lock().unwrap() = vec![dated(2, 1, "not a balance"), dated(1, 5, "£5")];
        let wait = balance_request_wait(&url, &config).await.as_secs_f64();
        assert!((wait - 2.0 * 86_400.0).abs() < 60.0, "{wait}");
        *inbox.lock().unwrap() = vec![dated(1, 8, "£5")];
        assert!(balance_request_wait(&url, &config).await.is_zero());
        // Unreadable: ask, rather than wait without knowing.
        *inbox.lock().unwrap() = vec![dated(1, 1, "broken")];
        assert!(balance_request_wait(&url, &config).await.is_zero());
    }

    #[tokio::test]
    async fn test_poll_counts_each_malformed_balance_reply_once() {
        let (url, inbox) = inbox_modem().await;
        // Polls twice, since the second poll must not change anything.
        let poll = async |bal: &Arc<BalanceState>, seen: &mut SeenMessages| {
            poll_sms(&url, false, seen, Some(bal)).await.unwrap();
            poll_sms(&url, false, seen, Some(bal)).await.unwrap();
            balance_and_failures(bal).await
        };
        let set = |messages: &[(i32, &str)]| {
            *inbox.lock().unwrap() = messages.iter().map(|(i, text)| sms(*i, text)).collect();
        };

        let (bal, mut seen) = (balance_state(), SeenMessages::default());
        set(&[(1, "bad")]);
        assert_eq!(poll(&bal, &mut seen).await, (None, 1));
        set(&[(2, "£5"), (1, "bad")]);
        assert_eq!(poll(&bal, &mut seen).await, (Some(5.0), 1));
        // Not hidden by the older valid reply, which stays the balance.
        set(&[(3, "bad"), (2, "£5"), (1, "bad")]);
        assert_eq!(poll(&bal, &mut seen).await, (Some(5.0), 2));
        set(&[(4, "£4"), (3, "bad"), (2, "£5"), (1, "bad")]);
        assert_eq!(poll(&bal, &mut seen).await, (Some(4.0), 2));
        // The newest was deleted: keep its value.
        set(&[(2, "£5")]);
        assert_eq!(poll(&bal, &mut seen).await, (Some(4.0), 2));

        // After a restart, only what is newer than the balance counts.
        set(&[(5, "bad"), (4, "£4"), (3, "bad")]);
        assert_eq!(
            poll(&balance_state(), &mut SeenMessages::default()).await,
            (Some(4.0), 1)
        );
    }

    #[test]
    fn test_modem_health_response() {
        let (status, body) = modem_health_response(Some(&modem::ModemHealth {
            sim_state: modem::SIM_READY,
            signal_bars: 4,
        }));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "OK: SIM ready, 4 bars\n");

        // No signal means no SMS, so it counts as unhealthy, not a warning.
        let (status, body) = modem_health_response(Some(&modem::ModemHealth {
            sim_state: modem::SIM_READY,
            signal_bars: 0,
        }));
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.starts_with("UNHEALTHY: No signal"), "{}", body);

        let (status, body) = modem_health_response(Some(&modem::ModemHealth {
            sim_state: 260,
            signal_bars: 4,
        }));
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("SIM PIN required"), "{}", body);

        let (status, body) = modem_health_response(None);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("Modem unreachable"), "{}", body);
    }

    #[tokio::test]
    async fn test_health_endpoints() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let server_handle = tokio::spawn(async move {
            let handle = setup_metrics();
            let rate_limiter = RateLimiter::new(100, 1000, vec![]);
            let config = ServerConfig {
                // Nothing listens here, so the modem probe fails.
                modem_url: "http://127.0.0.1:1".to_string(),
                prometheus_handle: handle,
                rate_limiter,
                #[cfg(feature = "alertmanager")]
                alert_phone_number: None,
                #[cfg(feature = "alertmanager")]
                alert_receivers: HashMap::new(),
                tls_cert: None,
                tls_key: None,
                http_redirect_port: None,
                redirect_host: None,
                log_sensitive: true,
                poll_interval: 0,
                balance: None,
                flags: Vec::new(),
            };
            start_server(listener, rx, config).await;
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = Client::new();
        // Liveness stays up even though the modem is unreachable.
        let response = client
            .get(format!("http://127.0.0.1:{}/health", port))
            .send()
            .await
            .expect("Failed to send request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "OK");

        let response = client
            .get(format!("http://127.0.0.1:{}/health/modem", port))
            .send()
            .await
            .expect("Failed to send request");
        assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.text().await.unwrap().contains("Modem unreachable"));

        tx.send(()).unwrap();
        server_handle.await.unwrap();
    }

    #[test]
    fn test_describe_modem_healthy() {
        let (colour, label, _) = describe_modem(Some(&modem::ModemHealth {
            sim_state: modem::SIM_READY,
            signal_bars: 4,
        }));
        assert_eq!(colour, "success");
        assert!(label.contains("4 bars"), "unexpected label: {}", label);
    }

    #[test]
    fn test_describe_modem_pin_locked() {
        // The state the modem sat in from 2026-07-19 to 2026-07-27.
        let (colour, label, detail) = describe_modem(Some(&modem::ModemHealth {
            sim_state: 260,
            signal_bars: 0,
        }));
        assert_eq!(colour, "danger");
        assert!(
            label.contains("PIN required"),
            "unexpected label: {}",
            label
        );
        assert!(detail.contains("260"));
    }

    #[test]
    fn test_describe_modem_distinguishes_no_sim_from_puk() {
        let no_sim = describe_modem(Some(&modem::ModemHealth {
            sim_state: 255,
            signal_bars: 0,
        }));
        let puk = describe_modem(Some(&modem::ModemHealth {
            sim_state: 261,
            signal_bars: 0,
        }));
        assert!(no_sim.1.contains("no SIM"), "got: {}", no_sim.1);
        assert!(puk.1.contains("PUK"), "got: {}", puk.1);
        assert_ne!(no_sim.1, puk.1);
    }

    #[test]
    fn test_describe_modem_ready_but_unregistered() {
        // Normal for ~60s after a modem restart, so it warns rather than errors.
        let (colour, label, _) = describe_modem(Some(&modem::ModemHealth {
            sim_state: modem::SIM_READY,
            signal_bars: 0,
        }));
        assert_eq!(colour, "warning");
        assert!(label.contains("No signal"), "unexpected label: {}", label);
    }

    #[test]
    fn test_describe_modem_unreachable_is_distinct_from_bad_sim() {
        let unreachable = describe_modem(None);
        let bad_sim = describe_modem(Some(&modem::ModemHealth {
            sim_state: 260,
            signal_bars: 0,
        }));
        assert_eq!(unreachable.0, "danger");
        assert!(unreachable.1.contains("unreachable"));
        assert_ne!(unreachable.1, bad_sim.1);
    }

    use super::*;
    use crate::metrics::setup_metrics;
    use axum::http::StatusCode;
    use reqwest::Client;
    use std::time::Duration; // For StatusCode in tests

    #[test]
    fn test_extract_country_code() {
        for (phone, code) in [
            ("+12025550123", "+1"),
            ("+447700900123", "+44"),
            (" +44 7700 900123", "+44"),
            ("00447700900123", "+44"),
            ("+4915112345678", "+49"),
            ("+358401234567", "+358"),
            ("+353851234567", "+353"),
            ("07700900123", "unknown"),
            ("38885", "unknown"),
            ("+", "unknown"),
            ("+35", "unknown"),
            ("+0123", "unknown"),
            ("", "unknown"),
        ] {
            assert_eq!(extract_country_code(phone), code, "{phone:?}");
        }
    }

    #[test]
    fn test_html_escape() {
        let input = r#"<div class="x">Tom & Jerry's</div>"#;
        let escaped = html_escape(input);
        assert_eq!(
            escaped,
            "&lt;div class=&quot;x&quot;&gt;Tom &amp; Jerry&#39;s&lt;/div&gt;"
        );
    }

    #[tokio::test]
    async fn test_start_server_hello_world() {
        // Find an available port for testing
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let modem_url = "http://localhost:8080".to_string(); // Dummy URL for the test

        let (tx, rx) = tokio::sync::oneshot::channel(); // New
        // Spawn the server in a background task
        let server_handle = tokio::spawn(async move {
            let handle = setup_metrics();
            let rate_limiter = RateLimiter::new(100, 1000, vec![]);
            let config = ServerConfig {
                modem_url,
                prometheus_handle: handle,
                rate_limiter,
                #[cfg(feature = "alertmanager")]
                alert_phone_number: None,
                #[cfg(feature = "alertmanager")]
                alert_receivers: HashMap::new(),
                tls_cert: None,
                tls_key: None,
                http_redirect_port: None,
                redirect_host: None,
                log_sensitive: true,
                poll_interval: 0,
                balance: None,
                flags: Vec::new(),
            };
            start_server(listener, rx, config).await;
        });

        // Give the server a moment to start
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Make a request to the server
        let client = Client::new();
        let response = client
            .get(format!("http://127.0.0.1:{}", port))
            .send()
            .await
            .expect("Failed to send request");

        // Assert the response
        assert!(response.status().is_success());
        let body = response.text().await.expect("Failed to get response body");
        assert!(body.contains("smser Gateway"));
        // Messages come from outside, so the page must insert them as text.
        assert!(!body.contains("innerHTML"));

        // Rejected before it reaches the modem or uses quota.
        for (to, message) in [(" ", "hi"), ("+447700900123", " ")] {
            let response = client
                .post(format!("http://127.0.0.1:{}/send-sms", port))
                .json(&serde_json::json!({"to": to, "message": message}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        tx.send(()).unwrap(); // New, send shutdown signal
        server_handle.await.unwrap(); // Wait for server to shut down cleanly. // New
    }

    #[tokio::test]
    async fn test_errors_are_marked_as_not_sent() {
        let (modem_url, _) = FakeModem::start(&["rejected"]).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/send-sms", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let config = ServerConfig {
            modem_url,
            prometheus_handle: setup_metrics(),
            rate_limiter: RateLimiter::new(1, 1, vec![]),
            #[cfg(feature = "alertmanager")]
            alert_phone_number: None,
            #[cfg(feature = "alertmanager")]
            alert_receivers: HashMap::new(),
            tls_cert: None,
            tls_key: None,
            http_redirect_port: None,
            redirect_host: None,
            log_sensitive: true,
            poll_interval: 0,
            balance: None,
            flags: Vec::new(),
        };
        let server = tokio::spawn(start_server(listener, rx, config));
        // The listener is bound already, so requests wait until it serves.
        for (message, status) in [
            ("", StatusCode::BAD_REQUEST),
            ("hi", StatusCode::BAD_GATEWAY),
            ("hi", StatusCode::TOO_MANY_REQUESTS),
        ] {
            let payload = serde_json::json!({"to": TO, "message": message});
            let request = Client::new().post(&url).json(&payload);
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[RESULT_HEADER], RESULT_NOT_SENT);
        }
        tx.send(()).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_metrics_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let modem_url = "http://localhost:8080".to_string();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let server_handle = tokio::spawn(async move {
            let handle = setup_metrics();
            crate::metrics::update_limits_metrics(100, 1000);
            let rate_limiter = RateLimiter::new(100, 1000, vec![]);
            let config = ServerConfig {
                modem_url,
                prometheus_handle: handle,
                rate_limiter,
                #[cfg(feature = "alertmanager")]
                alert_phone_number: None,
                #[cfg(feature = "alertmanager")]
                alert_receivers: HashMap::new(),
                tls_cert: None,
                tls_key: None,
                http_redirect_port: None,
                redirect_host: None,
                log_sensitive: true,
                poll_interval: 0,
                balance: None,
                flags: Vec::new(),
            };
            start_server(listener, rx, config).await;
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = Client::new();
        let response = client
            .get(format!("http://127.0.0.1:{}/metrics", port))
            .send()
            .await
            .expect("Failed to send request");

        assert!(response.status().is_success());
        let body = response.text().await.expect("Failed to get response body");
        assert!(body.contains("smser_hourly_limit 100"));
        assert!(body.contains("smser_daily_limit 1000"));
        assert!(body.contains("smser_http_requests_total"));
        assert!(body.contains("endpoint=\"/metrics\""));
        assert!(body.contains("smser_start_time_seconds"));
        assert!(body.contains("smser_version_info"));
        assert!(body.contains("version="));

        tx.send(()).unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_status_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let modem_url = "http://localhost:8080".to_string();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let server_handle = tokio::spawn(async move {
            let handle = setup_metrics();
            let rate_limiter = RateLimiter::new(100, 1000, vec![]);
            let config = ServerConfig {
                modem_url,
                prometheus_handle: handle,
                rate_limiter,
                #[cfg(feature = "alertmanager")]
                alert_phone_number: None,
                #[cfg(feature = "alertmanager")]
                alert_receivers: HashMap::new(),
                tls_cert: None,
                tls_key: None,
                http_redirect_port: None,
                redirect_host: None,
                log_sensitive: true,
                poll_interval: 0,
                balance: None,
                flags: Vec::new(),
            };
            start_server(listener, rx, config).await;
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = Client::new();
        let response = client
            .get(format!("http://127.0.0.1:{}/status", port))
            .send()
            .await
            .expect("Failed to send request");

        assert!(response.status().is_success());
        let body = response.text().await.expect("Failed to get response body");
        assert!(body.contains("SMS Server Status"));
        assert!(body.contains("Modem URL:</span> http://localhost:8080"));
        assert!(body.contains("Hourly Usage:</span> 0 / 100"));

        tx.send(()).unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    #[cfg(feature = "alertmanager")]
    async fn test_status_masks_phone_numbers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let server_handle = tokio::spawn(async move {
            let handle = setup_metrics();
            let rate_limiter = RateLimiter::new(100, 1000, vec![]);
            let config = ServerConfig {
                modem_url: "http://localhost:8080".to_string(),
                prometheus_handle: handle,
                rate_limiter,
                alert_phone_number: Some("+441234567890".to_string()),
                alert_receivers: HashMap::from([("ops".to_string(), "+449876543210".to_string())]),
                tls_cert: None,
                tls_key: None,
                http_redirect_port: None,
                redirect_host: None,
                log_sensitive: false,
                poll_interval: 0,
                balance: None,
                flags: Vec::new(),
            };
            start_server(listener, rx, config).await;
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let body = Client::new()
            .get(format!("http://127.0.0.1:{}/status", port))
            .send()
            .await
            .expect("Failed to send request")
            .text()
            .await
            .unwrap();
        assert!(!body.contains("+441234567890"));
        assert!(!body.contains("+449876543210"));
        assert!(body.contains("Alert Recipient:</span> (hidden)"));
        assert!(body.contains("Alert Receiver 'ops':</span> (hidden)"));

        tx.send(()).unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_flags_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let server_handle = tokio::spawn(async move {
            let handle = setup_metrics();
            let rate_limiter = RateLimiter::new(100, 1000, vec![]);
            let config = ServerConfig {
                modem_url: "http://localhost:8080".to_string(),
                prometheus_handle: handle,
                rate_limiter,
                #[cfg(feature = "alertmanager")]
                alert_phone_number: None,
                #[cfg(feature = "alertmanager")]
                alert_receivers: HashMap::new(),
                tls_cert: None,
                tls_key: None,
                http_redirect_port: None,
                redirect_host: None,
                log_sensitive: true,
                poll_interval: 0,
                balance: None,
                flags: vec![
                    Flag {
                        name: "--hourly-limit".to_string(),
                        value: Some("5".to_string()),
                        source: "command line".to_string(),
                    },
                    Flag {
                        name: "--tls-cert".to_string(),
                        value: None,
                        source: "unset".to_string(),
                    },
                ],
            };
            start_server(listener, rx, config).await;
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = Client::new();
        let body = client
            .get(format!("http://127.0.0.1:{}/flags", port))
            .send()
            .await
            .expect("Failed to send request")
            .text()
            .await
            .unwrap();
        assert!(body.contains("<code>--hourly-limit</code>"));
        assert!(body.contains("<code>5</code>"));
        assert!(body.contains("command line"));

        let json: serde_json::Value = client
            .get(format!("http://127.0.0.1:{}/flags?format=json", port))
            .send()
            .await
            .expect("Failed to send request")
            .json()
            .await
            .unwrap();
        assert_eq!(json[0]["name"], "--hourly-limit");
        assert_eq!(json[0]["value"], "5");
        assert!(json[1]["value"].is_null());
        assert_eq!(json[1]["source"], "unset");

        tx.send(()).unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    #[cfg(feature = "alertmanager")]
    async fn test_alertmanager_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let modem_url = "http://localhost:8080".to_string();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let server_handle = tokio::spawn(async move {
            let handle = setup_metrics();
            let rate_limiter = RateLimiter::new(100, 1000, vec![]);
            let config = ServerConfig {
                modem_url,
                prometheus_handle: handle,
                rate_limiter,
                alert_phone_number: Some("+441234567890".to_string()),
                alert_receivers: HashMap::new(),
                tls_cert: None,
                tls_key: None,
                http_redirect_port: None,
                redirect_host: None,
                log_sensitive: true,
                poll_interval: 0,
                balance: None,
                flags: Vec::new(),
            };
            start_server(listener, rx, config).await;
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let json = r#"{
  "version": "4",
  "groupKey": "{}:{alertname=\"TestAlert\"}",
  "truncatedAlerts": 0,
  "status": "firing",
  "receiver": "webhook",
  "groupLabels": {},
  "commonLabels": {
    "alertname": "TestAlert",
    "severity": "critical"
  },
  "commonAnnotations": {
    "summary": "Something is broken"
  },
  "externalURL": "http://localhost:9093",
  "alerts": []
}"#;

        let client = Client::new();
        let response = client
            .post(format!("http://127.0.0.1:{}/alertmanager", port))
            .header("Content-Type", "application/json")
            .body(json)
            .send()
            .await
            .expect("Failed to send request");

        // It will fail because modem is not there, but it should reach the modem call
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.text().await.expect("Failed to get response body");
        assert!(body.contains("Failed to get session info"));

        tx.send(()).unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    #[cfg(feature = "alertmanager")]
    async fn test_alertmanager_named_receiver() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let modem_url = "http://localhost:8080".to_string();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let server_handle = tokio::spawn(async move {
            let handle = setup_metrics();
            let rate_limiter = RateLimiter::new(100, 1000, vec![]);
            let mut receivers = HashMap::new();
            receivers.insert("oncall".to_string(), "+449876543210".to_string());
            let config = ServerConfig {
                modem_url,
                prometheus_handle: handle,
                rate_limiter,
                alert_phone_number: None,
                alert_receivers: receivers,
                tls_cert: None,
                tls_key: None,
                http_redirect_port: None,
                redirect_host: None,
                log_sensitive: true,
                poll_interval: 0,
                balance: None,
                flags: Vec::new(),
            };
            start_server(listener, rx, config).await;
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let json = r#"{
  "version": "4",
  "groupKey": "{}:{alertname=\"TestAlert\"}",
  "truncatedAlerts": 0,
  "status": "firing",
  "receiver": "sms-oncall",
  "groupLabels": {},
  "commonLabels": {
    "alertname": "TestAlert",
    "severity": "critical"
  },
  "commonAnnotations": {
    "summary": "Something is broken"
  },
  "externalURL": "http://localhost:9093",
  "alerts": []
}"#;

        let client = Client::new();

        // Known receiver should reach modem call (500 because modem is unavailable)
        let response = client
            .post(format!("http://127.0.0.1:{}/alertmanager/oncall", port))
            .header("Content-Type", "application/json")
            .body(json.to_string())
            .send()
            .await
            .expect("Failed to send request");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.text().await.unwrap();
        assert!(body.contains("Failed to get session info"));

        // Unknown receiver should return 404
        let response = client
            .post(format!("http://127.0.0.1:{}/alertmanager/unknown", port))
            .header("Content-Type", "application/json")
            .body(json.to_string())
            .send()
            .await
            .expect("Failed to send request");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = response.text().await.unwrap();
        assert!(body.contains("Unknown alert receiver"));

        tx.send(()).unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_get_sms_endpoint_error() {
        // Find an available port for testing
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let modem_url = "http://nonexistent.com".to_string(); // Simulate unavailable modem

        let (tx, rx) = tokio::sync::oneshot::channel(); // New
        // Spawn the server in a background task
        let server_handle = tokio::spawn(async move {
            let handle = setup_metrics();
            let rate_limiter = RateLimiter::new(100, 1000, vec![]);
            let config = ServerConfig {
                modem_url,
                prometheus_handle: handle,
                rate_limiter,
                #[cfg(feature = "alertmanager")]
                alert_phone_number: None,
                #[cfg(feature = "alertmanager")]
                alert_receivers: HashMap::new(),
                tls_cert: None,
                tls_key: None,
                http_redirect_port: None,
                redirect_host: None,
                log_sensitive: true,
                poll_interval: 0,
                balance: None,
                flags: Vec::new(),
            };
            start_server(listener, rx, config).await;
        });

        // Give the server a moment to start
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Make a request to the server
        let client = Client::new();
        let response = client
            .get(format!(
                "http://127.0.0.1:{}/get-sms?count=1&box_type=1",
                port
            ))
            .send()
            .await
            .expect("Failed to send request");

        // Assert the response
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.text().await.expect("Failed to get response body");
        assert!(body.contains("Failed to get session info"));
        tx.send(()).unwrap(); // New, send shutdown signal
        server_handle.await.unwrap(); // Wait for server to shut down cleanly. // New
    }

    #[tokio::test]
    async fn test_start_server_tls() {
        // Generate a self-signed certificate
        let subject_alt_names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
        let cert = rcgen::generate_simple_self_signed(subject_alt_names).unwrap();
        let cert_pem = cert.cert.pem();
        let key_pem = cert.signing_key.serialize_pem();

        // Write cert and key to temporary files
        let cert_path = std::env::temp_dir().join("smser_test_cert.pem");
        let key_path = std::env::temp_dir().join("smser_test_key.pem");
        std::fs::write(&cert_path, &cert_pem).unwrap();
        std::fs::write(&key_path, &key_pem).unwrap();

        // Find an available port for testing
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let modem_url = "http://localhost:8080".to_string();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let cert_path_clone = cert_path.clone();
        let key_path_clone = key_path.clone();

        // Spawn the server in a background task
        let server_handle = tokio::spawn(async move {
            let handle = setup_metrics();
            let rate_limiter = RateLimiter::new(100, 1000, vec![]);
            let config = ServerConfig {
                modem_url,
                prometheus_handle: handle,
                rate_limiter,
                #[cfg(feature = "alertmanager")]
                alert_phone_number: None,
                #[cfg(feature = "alertmanager")]
                alert_receivers: HashMap::new(),
                tls_cert: Some(cert_path_clone),
                tls_key: Some(key_path_clone),
                http_redirect_port: None,
                redirect_host: None,
                log_sensitive: true,
                poll_interval: 0,
                balance: None,
                flags: Vec::new(),
            };
            start_server(listener, rx, config).await;
        });

        // Give the server a moment to start
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Make a request to the server using HTTPS
        // We need to disable certificate verification because it's a self-signed cert
        let client = Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();

        let response = client
            .get(format!("https://127.0.0.1:{}", port))
            .send()
            .await
            .expect("Failed to send request");

        // Assert the response
        assert!(response.status().is_success());
        let body = response.text().await.expect("Failed to get response body");
        assert!(body.contains("smser Gateway"));

        // Clients that can do it get a post-quantum key exchange, and others
        // can still connect.
        let cert = cert.cert.der().clone();
        let negotiate = move |offered: Vec<&'static dyn rustls::crypto::SupportedKxGroup>| {
            use rustls::{ClientConfig, ClientConnection, RootCertStore};
            let mut provider = rustls::crypto::aws_lc_rs::default_provider();
            provider.kx_groups = offered;
            let mut roots = RootCertStore::empty();
            roots.add(cert.clone()).unwrap();
            let config = ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let name = "localhost".try_into().unwrap();
            let mut tls = ClientConnection::new(Arc::new(config), name).unwrap();
            let mut socket = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            while tls.is_handshaking() {
                tls.complete_io(&mut socket).unwrap();
            }
            tls.negotiated_key_exchange_group().unwrap().name()
        };
        tokio::task::spawn_blocking(move || {
            use aws_lc_rs::kx_group;
            use rustls::{NamedGroup, crypto::aws_lc_rs};
            let all = aws_lc_rs::default_provider().kx_groups;
            assert_eq!(negotiate(all), NamedGroup::X25519MLKEM768);
            assert_eq!(negotiate(vec![kx_group::X25519]), NamedGroup::X25519);
            assert_eq!(negotiate(vec![kx_group::SECP384R1]), NamedGroup::secp384r1);
        })
        .await
        .unwrap();

        // Clean up
        tx.send(()).unwrap();
        server_handle.await.unwrap();
        let _ = std::fs::remove_file(cert_path);
        let _ = std::fs::remove_file(key_path);
    }
}
