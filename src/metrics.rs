use metrics::{Unit, counter, describe_counter, describe_gauge, gauge};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static PROMETHEUS_HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

/// Per-client rate limit configuration
#[derive(Clone, Debug, PartialEq)]
pub struct ClientLimit {
    pub name: String,
    pub hourly_limit: u32,
    pub daily_limit: u32,
}

impl ClientLimit {
    /// Parse a client limit from "name:hourly:daily" format
    pub fn parse(s: &str) -> Result<Self, String> {
        // From the right, as names like "alertmanager:oncall" contain a colon.
        let mut parts = s.rsplitn(3, ':');
        let (Some(daily), Some(hourly), Some(name)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(format!(
                "Invalid client limit format '{}'. Expected 'name:hourly:daily'",
                s
            ));
        };
        let name = name.to_string();
        if name.is_empty() {
            return Err("Client name cannot be empty".to_string());
        }
        let hourly_limit = hourly
            .parse()
            .map_err(|_| format!("Invalid hourly limit '{}'", hourly))?;
        let daily_limit = daily
            .parse()
            .map_err(|_| format!("Invalid daily limit '{}'", daily))?;
        Ok(Self {
            name,
            hourly_limit,
            daily_limit,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct RateLimitStatus {
    pub hourly_usage: u32,
    pub hourly_limit: u32,
    pub daily_usage: u32,
    pub daily_limit: u32,
}

#[derive(Debug, Serialize)]
pub struct ClientRateLimitStatus {
    pub name: String,
    pub hourly_usage: u32,
    pub hourly_limit: u32,
    pub daily_usage: u32,
    pub daily_limit: u32,
}

#[derive(Clone, Debug)]
pub struct RateLimiter {
    hourly_limit: u32,
    daily_limit: u32,
    client_limits: HashMap<String, (u32, u32)>, // name -> (hourly, daily)
    state: Arc<Mutex<RateLimitState>>,
}

#[derive(Debug)]
struct RateLimitState {
    hourly_count: u32,
    daily_count: u32,
    last_reset_hour: Instant,
    last_reset_day: Instant,
    // Per-client state: name -> (hourly_count, daily_count, last_reset_hour, last_reset_day)
    client_state: HashMap<String, ClientRateLimitState>,
}

#[derive(Debug)]
struct ClientRateLimitState {
    hourly_count: u32,
    daily_count: u32,
    last_reset_hour: Instant,
    last_reset_day: Instant,
}

impl ClientRateLimitState {
    fn new() -> Self {
        Self {
            hourly_count: 0,
            daily_count: 0,
            last_reset_hour: Instant::now(),
            last_reset_day: Instant::now(),
        }
    }

    fn update(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_reset_hour) >= Duration::from_secs(3600) {
            self.hourly_count = 0;
            self.last_reset_hour = now;
        }
        if now.duration_since(self.last_reset_day) >= Duration::from_secs(86400) {
            self.daily_count = 0;
            self.last_reset_day = now;
        }
    }
}

impl RateLimitState {
    fn update(&mut self) {
        let now = Instant::now();
        // Check if hour has passed
        if now.duration_since(self.last_reset_hour) >= Duration::from_secs(3600) {
            self.hourly_count = 0;
            self.last_reset_hour = now;
        }

        // Check if day has passed
        if now.duration_since(self.last_reset_day) >= Duration::from_secs(86400) {
            self.daily_count = 0;
            self.last_reset_day = now;
        }
    }
}

impl RateLimiter {
    pub fn new(hourly_limit: u32, daily_limit: u32, client_limits: Vec<ClientLimit>) -> Self {
        let client_limits_map: HashMap<String, (u32, u32)> = client_limits
            .into_iter()
            .map(|cl| (cl.name, (cl.hourly_limit, cl.daily_limit)))
            .collect();
        Self {
            hourly_limit,
            daily_limit,
            client_limits: client_limits_map,
            state: Arc::new(Mutex::new(RateLimitState {
                hourly_count: 0,
                daily_count: 0,
                last_reset_hour: Instant::now(),
                last_reset_day: Instant::now(),
                client_state: HashMap::new(),
            })),
        }
    }

    pub fn check_and_increment(&self, client: Option<&str>) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        state.update();

        // Check global limits first
        if state.hourly_count >= self.hourly_limit {
            return Err(format!("Hourly limit of {} reached", self.hourly_limit));
        }

        if state.daily_count >= self.daily_limit {
            return Err(format!("Daily limit of {} reached", self.daily_limit));
        }

        // Check per-client limits if client is specified and configured
        if let Some(client_name) = client
            && let Some(&(client_hourly, client_daily)) = self.client_limits.get(client_name)
        {
            // Get or create client state
            let client_state = state
                .client_state
                .entry(client_name.to_string())
                .or_insert_with(ClientRateLimitState::new);
            client_state.update();

            if client_state.hourly_count >= client_hourly {
                return Err(format!(
                    "Client '{}' hourly limit of {} reached",
                    client_name, client_hourly
                ));
            }

            if client_state.daily_count >= client_daily {
                return Err(format!(
                    "Client '{}' daily limit of {} reached",
                    client_name, client_daily
                ));
            }

            // Increment client counters
            client_state.hourly_count += 1;
            client_state.daily_count += 1;
        }
        // If client name provided but not configured, just use global limits

        // Increment global counters
        state.hourly_count += 1;
        state.daily_count += 1;

        Ok(())
    }

    /// Sets the usage gauges. Call this on every scrape: usage also falls when
    /// a window expires, which no send announces.
    pub fn publish_usage(&self) {
        let status = self.get_status();
        gauge!("smser_hourly_usage").set(status.hourly_usage as f64);
        gauge!("smser_daily_usage").set(status.daily_usage as f64);
        for cs in self.get_client_status() {
            gauge!("smser_client_hourly_usage", "client" => cs.name.clone())
                .set(cs.hourly_usage as f64);
            gauge!("smser_client_daily_usage", "client" => cs.name).set(cs.daily_usage as f64);
        }
    }

    pub fn get_status(&self) -> RateLimitStatus {
        let mut state = self.state.lock().unwrap();
        state.update();

        RateLimitStatus {
            hourly_usage: state.hourly_count,
            hourly_limit: self.hourly_limit,
            daily_usage: state.daily_count,
            daily_limit: self.daily_limit,
        }
    }

    /// Returns status for all configured clients
    pub fn get_client_status(&self) -> Vec<ClientRateLimitStatus> {
        let mut state = self.state.lock().unwrap();

        self.client_limits
            .iter()
            .map(|(name, &(hourly_limit, daily_limit))| {
                let (hourly_usage, daily_usage) =
                    if let Some(client_state) = state.client_state.get_mut(name) {
                        client_state.update();
                        (client_state.hourly_count, client_state.daily_count)
                    } else {
                        (0, 0)
                    };

                ClientRateLimitStatus {
                    name: name.clone(),
                    hourly_usage,
                    hourly_limit,
                    daily_usage,
                    daily_limit,
                }
            })
            .collect()
    }
}

pub fn setup_metrics() -> PrometheusHandle {
    PROMETHEUS_HANDLE
        .get_or_init(|| {
            let builder = PrometheusBuilder::new();
            let handle = builder
                .install_recorder()
                .expect("failed to install Prometheus recorder");

            describe_counter!(
                "smser_sms_sent_total",
                Unit::Count,
                "Total number of SMS the modem reported as sent"
            );
            describe_counter!(
                "smser_sms_failed_total",
                Unit::Count,
                "Messages that could not be sent, after any retries"
            );
            describe_counter!(
                "smser_sms_unconfirmed_total",
                Unit::Count,
                "Messages handed to the modem whose result could not be read"
            );
            describe_counter!(
                "smser_sms_retries_total",
                Unit::Count,
                "Extra send attempts after the modem reported a failure"
            );
            describe_counter!(
                "smser_http_requests_total",
                Unit::Count,
                "Total number of HTTP requests"
            );
            describe_counter!(
                "smser_sms_country_total",
                Unit::Count,
                "Total number of SMS sent by country code"
            );
            describe_gauge!("smser_hourly_limit", Unit::Count, "Hourly SMS limit");
            describe_gauge!("smser_daily_limit", Unit::Count, "Daily SMS limit");
            describe_gauge!(
                "smser_hourly_usage",
                Unit::Count,
                "Current hourly SMS usage"
            );
            describe_gauge!("smser_daily_usage", Unit::Count, "Current daily SMS usage");
            describe_gauge!(
                "smser_client_hourly_usage",
                Unit::Count,
                "Current hourly SMS usage per client"
            );
            describe_gauge!(
                "smser_client_daily_usage",
                Unit::Count,
                "Current daily SMS usage per client"
            );
            describe_gauge!(
                "smser_client_hourly_limit",
                Unit::Count,
                "Configured hourly SMS limit per client"
            );
            describe_gauge!(
                "smser_client_daily_limit",
                Unit::Count,
                "Configured daily SMS limit per client"
            );
            describe_gauge!(
                "smser_sms_stored",
                Unit::Count,
                "Number of SMS messages in the modem's inbox"
            );
            describe_gauge!(
                "smser_start_time_seconds",
                Unit::Seconds,
                "Start time of the server in Unix seconds"
            );
            describe_gauge!(
                "smser_version_info",
                Unit::Count,
                "Version information of the server"
            );
            describe_gauge!(
                "smser_modem_reachable",
                Unit::Count,
                "Whether the modem HTTP API answered the last health probe (1 or 0)"
            );
            describe_gauge!(
                "smser_modem_sim_ready",
                Unit::Count,
                "Whether the SIM is unlocked and usable (1 or 0)"
            );
            describe_gauge!(
                "smser_modem_sim_state",
                Unit::Count,
                "Raw modem SIM state code (257 ready, 260 PIN required, 261 PUK required)"
            );
            describe_gauge!(
                "smser_modem_signal_bars",
                Unit::Count,
                "Modem signal strength, 0-5. Zero means not registered on a network"
            );
            describe_gauge!(
                "smser_account_balance",
                Unit::Count,
                "Account balance as reported by the provider over SMS, labelled by provider and currency"
            );
            describe_gauge!(
                "smser_account_balance_timestamp_seconds",
                Unit::Seconds,
                "Unix time the balance was last successfully parsed. A balance that stops                  advancing looks healthy and is not"
            );
            describe_counter!(
                "smser_balance_requests_sent_total",
                Unit::Count,
                "Balance request messages sent"
            );
            describe_counter!(
                "smser_balance_replies_parsed_total",
                Unit::Count,
                "Balance values successfully parsed from provider replies"
            );
            describe_counter!(
                "smser_balance_parse_failures_total",
                Unit::Count,
                "Messages from the balance sender that did not match the configured pattern"
            );
            describe_gauge!(
                "smser_modem_last_probe_timestamp_seconds",
                Unit::Seconds,
                "Unix time of the last completed modem health probe"
            );

            handle
        })
        .clone()
}

pub fn update_limits_metrics(hourly: u32, daily: u32) {
    gauge!("smser_hourly_limit").set(hourly as f64);
    gauge!("smser_daily_limit").set(daily as f64);

    // Publish the usage metrics at zero so they exist from startup.
    //
    // The metrics crate only registers a metric on first use, and these are
    // otherwise only touched when an SMS is sent -- so after a restart they
    // disappeared from /metrics entirely until the next send. That leaves
    // dashboards showing "No data" rather than zero, and makes the series
    // unusable for alerting, since absent() cannot distinguish "no sends yet"
    // from "exporter broken".
    gauge!("smser_hourly_usage").set(0.0);
    gauge!("smser_daily_usage").set(0.0);
    counter!("smser_sms_sent_total").increment(0);
    counter!("smser_sms_failed_total").increment(0);
    counter!("smser_sms_unconfirmed_total").increment(0);
    counter!("smser_sms_retries_total").increment(0);
}

pub fn update_client_limits_metrics(client_limits: &[ClientLimit]) {
    for cl in client_limits {
        gauge!("smser_client_hourly_limit", "client" => cl.name.clone())
            .set(cl.hourly_limit as f64);
        gauge!("smser_client_daily_limit", "client" => cl.name.clone()).set(cl.daily_limit as f64);
    }
}

/// Publish the result of a modem health probe.
///
/// `health` is `None` when the modem could not be reached at all. The SIM and
/// signal gauges are zeroed in that case rather than left at their last value,
/// so a modem that vanishes does not keep reporting a healthy SIM.
pub fn record_modem_health(health: Option<&crate::modem::ModemHealth>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    gauge!("smser_modem_last_probe_timestamp_seconds").set(now);

    match health {
        Some(h) => {
            gauge!("smser_modem_reachable").set(1.0);
            gauge!("smser_modem_sim_ready").set(if h.sim_ready() { 1.0 } else { 0.0 });
            gauge!("smser_modem_sim_state").set(h.sim_state as f64);
            gauge!("smser_modem_signal_bars").set(h.signal_bars as f64);
        }
        None => {
            gauge!("smser_modem_reachable").set(0.0);
            gauge!("smser_modem_sim_ready").set(0.0);
            gauge!("smser_modem_sim_state").set(0.0);
            gauge!("smser_modem_signal_bars").set(0.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rate_limiter_hourly_limit() {
        let limiter = RateLimiter::new(2, 10, vec![]);
        assert!(limiter.check_and_increment(None).is_ok());
        assert!(limiter.check_and_increment(None).is_ok());
        let result = limiter.check_and_increment(None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Hourly limit of 2 reached"));
    }

    #[test]
    fn test_rate_limiter_daily_limit() {
        let limiter = RateLimiter::new(10, 2, vec![]);
        assert!(limiter.check_and_increment(None).is_ok());
        assert!(limiter.check_and_increment(None).is_ok());
        let result = limiter.check_and_increment(None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Daily limit of 2 reached"));
    }

    #[test]
    fn test_rate_limiter_client_limit() {
        let client_limits = vec![ClientLimit {
            name: "test_client".to_string(),
            hourly_limit: 2,
            daily_limit: 10,
        }];
        let limiter = RateLimiter::new(100, 1000, client_limits);

        // Client-specific limits
        assert!(limiter.check_and_increment(Some("test_client")).is_ok());
        assert!(limiter.check_and_increment(Some("test_client")).is_ok());
        let result = limiter.check_and_increment(Some("test_client"));
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .contains("Client 'test_client' hourly limit of 2 reached")
        );

        // Unknown client uses global limits
        assert!(limiter.check_and_increment(Some("unknown_client")).is_ok());
    }

    #[test]
    fn test_rate_limiter_client_counts_against_global() {
        let client_limits = vec![ClientLimit {
            name: "test_client".to_string(),
            hourly_limit: 10,
            daily_limit: 100,
        }];
        let limiter = RateLimiter::new(2, 10, client_limits);

        // Client requests count against global limit
        assert!(limiter.check_and_increment(Some("test_client")).is_ok());
        assert!(limiter.check_and_increment(Some("test_client")).is_ok());
        // Global limit reached
        let result = limiter.check_and_increment(Some("test_client"));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Hourly limit of 2 reached"));
    }

    #[test]
    fn test_client_limit_parse() {
        let cl = ClientLimit::parse("myapp:5:20").unwrap();
        assert_eq!(cl.name, "myapp");
        assert_eq!(cl.hourly_limit, 5);
        assert_eq!(cl.daily_limit, 20);

        let cl = ClientLimit::parse("alertmanager:oncall:10:100").unwrap();
        assert_eq!(cl.name, "alertmanager:oncall");
        assert_eq!((cl.hourly_limit, cl.daily_limit), (10, 100));

        assert!(ClientLimit::parse("invalid").is_err());
        assert!(ClientLimit::parse(":5:20").is_err());
        assert!(ClientLimit::parse("name:abc:20").is_err());
    }

    #[test]
    fn test_usage_gauges_fall_when_the_window_expires() {
        let handle = setup_metrics();
        let limiter =
            RateLimiter::new(100, 1000, vec![ClientLimit::parse("expiry:10:20").unwrap()]);
        // Only the client gauges: other tests write the global ones.
        let usage = |window: &str| {
            limiter.publish_usage();
            let name = format!("smser_client_{window}_usage{{client=\"expiry\"}} ");
            let text = handle.render();
            let line = text.lines().find(|l| l.starts_with(&name)).unwrap();
            line[name.len()..].to_string()
        };
        assert_eq!((usage("hourly"), usage("daily")), ("0".into(), "0".into()));
        limiter.check_and_increment(Some("expiry")).unwrap();
        assert_eq!((usage("hourly"), usage("daily")), ("1".into(), "1".into()));

        let age = |secs| {
            let then = Instant::now()
                .checked_sub(Duration::from_secs(secs))
                .unwrap();
            let mut state = limiter.state.lock().unwrap();
            state.last_reset_hour = then;
            state.last_reset_day = then;
            let client = state.client_state.get_mut("expiry").unwrap();
            client.last_reset_hour = then;
            client.last_reset_day = then;
        };
        age(3601);
        // Reading the status first resets the counters, but not the gauges.
        assert_eq!(limiter.get_status().hourly_usage, 0);
        limiter.get_client_status();
        assert_eq!((usage("hourly"), usage("daily")), ("0".into(), "1".into()));
        age(86401);
        assert_eq!((usage("hourly"), usage("daily")), ("0".into(), "0".into()));
        assert_eq!(limiter.get_status().daily_usage, 0);
    }
}
