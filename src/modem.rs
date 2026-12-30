use quick_xml::de::from_str;
use quick_xml::se::to_string;
use reqwest::Client as HttpClient;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tracing::warn;

// Re-export types for backwards compatibility
pub use crate::types::{BoxType, Priority, SmsMessage, SmsStat, SmsType, SortType};

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename = "error")]
pub struct ModemErrorResponse {
    pub code: i32,
    pub message: String,
}

#[derive(Debug)]
pub enum Error {
    ReqwestError(reqwest::Error),
    XmlParseError(quick_xml::DeError),
    XmlSerializeError(quick_xml::SeError),
    ModemError {
        code: i32,
        message: String,
    },
    SessionError(String),
    /// No session could be opened, so nothing was handed to the modem.
    SessionUnavailable(Box<Error>),
    /// The modem accepted the message but reported, on every attempt, that it
    /// could not send it.
    SendFailed {
        attempts: u32,
    },
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::ReqwestError(e) => write!(f, "HTTP request error: {}", e),
            Error::XmlParseError(e) => write!(f, "XML parsing error: {}", e),
            Error::XmlSerializeError(e) => write!(f, "XML serialization error: {}", e),
            Error::ModemError { code, message } => {
                write!(f, "Modem error code {}: {}", code, message)
            }
            Error::SessionError(msg) => write!(f, "Session error: {}", msg),
            Error::SessionUnavailable(e) => write!(f, "Failed to get session info: {}", e),
            Error::SendFailed { attempts } => {
                write!(
                    f,
                    "Modem could not send the SMS after {} attempt(s)",
                    attempts
                )
            }
            Error::Other(msg) => write!(f, "Other error: {}", msg),
        }
    }
}

impl std::error::Error for Error {}

impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        Error::ReqwestError(err)
    }
}

impl From<quick_xml::DeError> for Error {
    fn from(err: quick_xml::DeError) -> Self {
        Error::XmlParseError(err)
    }
}

impl From<quick_xml::SeError> for Error {
    fn from(err: quick_xml::SeError) -> Self {
        Error::XmlSerializeError(err)
    }
}

/// Represents the XML response from /api/webserver/SesTokInfo
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename = "response")]
pub struct SessionInfo {
    #[serde(rename = "SesInfo")]
    pub session_id: String,
    #[serde(rename = "TokInfo")]
    pub token: String,
}

/// Represents the SMS list request XML
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename = "request")]
pub struct SmsListRequest {
    #[serde(rename = "PageIndex")]
    pub page_index: i32,
    #[serde(rename = "ReadCount")]
    pub read_count: u32,
    #[serde(rename = "BoxType")]
    pub box_type: BoxType,
    #[serde(rename = "SortType")]
    pub sort_type: SortType,
    #[serde(rename = "Ascending")]
    pub ascending: i32,
    #[serde(rename = "UnreadPreferred")]
    pub unread_preferred: i32,
}

/// Represents the Messages wrapper in the SMS list response
#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename = "Messages")]
pub struct SmsMessages {
    #[serde(rename = "Message", default)]
    pub message: Vec<SmsMessage>,
}

/// Represents the SMS list response XML
#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename = "response")]
pub struct SmsListResponse {
    #[serde(rename = "Count")]
    pub count: i32,
    #[serde(rename = "Messages")]
    pub messages: SmsMessages,
}

/// Parameters for fetching the SMS list.
pub struct SmsListParams {
    pub box_type: BoxType,
    pub sort_type: SortType,
    pub read_count: u32,
    pub ascending: bool,
    pub unread_preferred: bool,
}

/// Fetches the SMS list from the modem.
pub async fn get_sms_list(
    modem_url: &str,
    session_id: &str,
    token: &str,
    params: SmsListParams,
) -> Result<SmsListResponse, Error> {
    let client = HttpClient::builder()
        .timeout(std::time::Duration::new(10, 0)) // 10 seconds
        .build()?;
    let url = format!("{}/api/sms/sms-list", modem_url);

    let sms_list_request = SmsListRequest {
        page_index: 1,
        read_count: params.read_count, // Fetching up to 20 messages for now
        box_type: params.box_type,
        sort_type: params.sort_type,
        ascending: if params.ascending { 1 } else { 0 },
        unread_preferred: if params.unread_preferred { 1 } else { 0 },
    };

    let xml_payload = to_string(&sms_list_request)?;

    let cookie = format!("SessionID={}", session_id);

    let response = client
        .post(&url)
        .header("Cookie", cookie)
        .header("X-Requested-With", "XMLHttpRequest")
        .header("__RequestVerificationToken", token)
        .header("Content-Type", "text/xml")
        .body(xml_payload)
        .send()
        .await?;

    let response_text = response.text().await?;

    match from_str::<SmsListResponse>(&response_text) {
        Ok(sms_list_response) => Ok(sms_list_response),
        Err(e) => {
            let error_response: Result<ModemErrorResponse, _> = from_str(&response_text);
            match error_response {
                Ok(err) => Err(Error::ModemError {
                    code: err.code,
                    message: err.message,
                }),
                Err(_) => Err(Error::Other(format!(
                    "Failed to get SMS list: {} Error: {}",
                    response_text, e
                ))),
            }
        }
    }
}

/// Represents a phone number in the SMS request XML
#[derive(Debug, Serialize, PartialEq)]
pub struct Phones {
    #[serde(rename = "Phone")]
    pub phone: Vec<String>,
}

/// Represents the SMS sending request XML
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename = "request")]
pub struct SmsRequest {
    #[serde(rename = "Index")]
    pub index: i32,
    #[serde(rename = "Phones")]
    pub phones: Phones,
    #[serde(rename = "Sca")]
    pub sca: String,
    #[serde(rename = "Content")]
    pub content: String,
    #[serde(rename = "Length")]
    pub length: i32,
    #[serde(rename = "Reserved")]
    pub reserved: i32,
    #[serde(rename = "Date")]
    pub date: i32,
}

/// Fetches the session ID and token from the modem.
pub async fn get_session_info(modem_url: &str) -> Result<(String, String), Error> {
    let client = HttpClient::builder()
        .timeout(std::time::Duration::new(10, 0)) // 10 seconds
        .build()?;
    let url = format!("{}/api/webserver/SesTokInfo", modem_url);
    let response = client.get(&url).send().await?;
    let response_text = response.text().await?;

    let session_info: Result<SessionInfo, _> = from_str(&response_text);

    match session_info {
        Ok(info) => {
            let session_id = info
                .session_id
                .strip_prefix("SessionID=")
                .ok_or_else(|| {
                    Error::SessionError("SesInfo did not start with 'SessionID='".to_string())
                })?
                .to_string();
            Ok((session_id, info.token))
        }
        Err(_) => {
            let error_response: Result<ModemErrorResponse, _> = from_str(&response_text);
            match error_response {
                Ok(err) => Err(Error::ModemError {
                    code: err.code,
                    message: err.message,
                }),
                Err(_) => Err(Error::Other(format!(
                    "Failed to get session info: {}",
                    response_text
                ))),
            }
        }
    }
}

/// Hands an SMS to the modem.
///
/// `Ok` only means the modem *accepted* the message. It sends asynchronously
/// and may still fail; use [`send_sms_confirmed`] to find out.
pub async fn send_sms(
    modem_url: &str,
    session_id: &str,
    token: &str,
    to: &str,
    message: &str,
    dry_run: bool,
) -> Result<(), Error> {
    let client = HttpClient::builder()
        .timeout(std::time::Duration::new(10, 0)) // 10 seconds
        .build()?;
    let url = format!("{}/api/sms/send-sms", modem_url);

    let to_clean: String = to.chars().filter(|c| !c.is_whitespace()).collect();

    let sms_request = SmsRequest {
        index: -1,
        phones: Phones {
            phone: vec![to_clean],
        },
        sca: "".to_string(),
        content: message.to_string(),
        length: message.len() as i32,
        reserved: -1,
        date: -1,
    };

    let xml_payload = to_string(&sms_request)?;

    let cookie = format!("SessionID={}", session_id);

    if dry_run {
        Ok(())
    } else {
        let response = client
            .post(&url)
            .header("Cookie", cookie)
            .header("X-Requested-With", "XMLHttpRequest")
            .header("__RequestVerificationToken", token)
            .header("Content-Type", "text/xml")
            .body(xml_payload)
            .send()
            .await?;

        let response_text = response.text().await?;

        if response_text.contains("<response>OK</response>") {
            Ok(())
        } else {
            let error_response: Result<ModemErrorResponse, _> = from_str(&response_text);
            match error_response {
                Ok(err) => Err(Error::ModemError {
                    code: err.code,
                    message: err.message,
                }),
                Err(_) => Err(Error::Other(format!(
                    "Failed to send SMS: {}",
                    response_text
                ))),
            }
        }
    }
}

/// Result of the most recent send, from `/api/sms/send-status`.
///
/// While sending, `Phone` holds the recipient. Afterwards the number moves to
/// `SucPhone` or `FailPhone`. Unused elements are present but empty.
#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(rename = "response")]
struct SendStatusResponse {
    #[serde(rename = "SucPhone", default)]
    suc_phone: Option<String>,
    #[serde(rename = "FailPhone", default)]
    fail_phone: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SendStatus {
    Pending,
    Sent,
    Failed,
}

impl SendStatusResponse {
    /// Status of the send to `to`. A result for another number is a leftover
    /// from an earlier send, so it counts as pending.
    fn status_for(&self, to: &str) -> SendStatus {
        let lists = |field: &Option<String>| {
            field
                .as_deref()
                .unwrap_or("")
                .split([',', ';'])
                .any(|phone| same_number(phone, to))
        };
        if lists(&self.fail_phone) {
            SendStatus::Failed
        } else if lists(&self.suc_phone) {
            SendStatus::Sent
        } else {
            SendStatus::Pending
        }
    }
}

/// Compares the last nine digits, so `07700 900123` equals `+447700900123`.
fn same_number(a: &str, b: &str) -> bool {
    let tail = |s: &str| -> String {
        let digits: Vec<char> = s.chars().filter(char::is_ascii_digit).collect();
        digits[digits.len().saturating_sub(9)..].iter().collect()
    };
    let a = tail(a);
    !a.is_empty() && a == tail(b)
}

async fn get_send_status(modem_url: &str, session_id: &str, to: &str) -> Result<SendStatus, Error> {
    let client = HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let text = client
        .get(format!("{}/api/sms/send-status", modem_url))
        .header("Cookie", format!("SessionID={}", session_id))
        .send()
        .await?
        .text()
        .await?;
    // Check for an error first: every field is optional, so an error document
    // would otherwise parse as "pending".
    if let Ok(err) = from_str::<ModemErrorResponse>(&text) {
        return Err(Error::ModemError {
            code: err.code,
            message: err.message,
        });
    }
    let response: SendStatusResponse = from_str(&text)?;
    Ok(response.status_for(to))
}

/// Timing for [`send_sms_confirmed`].
#[derive(Debug, Clone)]
pub struct SendPolicy {
    /// Delay before each status check.
    pub poll_interval: Duration,
    /// How long to wait for a result before giving up on knowing.
    pub poll_timeout: Duration,
    /// Pause before each retry. Its length is the number of retries.
    pub retry_delays: Vec<Duration>,
}

impl Default for SendPolicy {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(1),
            poll_timeout: Duration::from_secs(30),
            retry_delays: vec![Duration::from_secs(5), Duration::from_secs(15)],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SendOutcome {
    /// The modem reported the message as sent. This means the network took it,
    /// not that the phone received it.
    Sent { attempts: u32 },
    /// The modem accepted the message but no result could be read in time.
    Unconfirmed { attempts: u32 },
}

/// The modem reports only the status of its latest send, so a send and its
/// confirmation must not overlap with another one.
static SEND_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Sends an SMS, waits for the modem to report the result, and retries if it
/// failed.
///
/// Only a failure *reported by the modem* is retried. If the result is unknown
/// the message may well have gone out, and retrying would send it twice.
pub async fn send_sms_confirmed(
    modem_url: &str,
    to: &str,
    message: &str,
    policy: &SendPolicy,
) -> Result<SendOutcome, Error> {
    let mut attempts = 0;
    loop {
        attempts += 1;
        // The lock is released between attempts so others can send.
        let status = {
            let _guard = SEND_LOCK.lock().await;
            let (session_id, token) = get_session_info(modem_url)
                .await
                .map_err(|e| Error::SessionUnavailable(Box::new(e)))?;
            send_sms(modem_url, &session_id, &token, to, message, false).await?;
            wait_for_result(modem_url, session_id, to, policy).await
        };
        match status {
            SendStatus::Sent => return Ok(SendOutcome::Sent { attempts }),
            SendStatus::Pending => {
                warn!("Modem did not report whether the SMS was sent; not retrying");
                return Ok(SendOutcome::Unconfirmed { attempts });
            }
            SendStatus::Failed => match policy.retry_delays.get(attempts as usize - 1) {
                Some(delay) => {
                    warn!(
                        "Modem failed to send the SMS (attempt {}), retrying in {:?}",
                        attempts, delay
                    );
                    tokio::time::sleep(*delay).await;
                }
                None => return Err(Error::SendFailed { attempts }),
            },
        }
    }
}

/// Polls until the modem reports a result. `Pending` means it never did.
async fn wait_for_result(
    modem_url: &str,
    mut session_id: String,
    to: &str,
    policy: &SendPolicy,
) -> SendStatus {
    let poll = async {
        loop {
            tokio::time::sleep(policy.poll_interval).await;
            match get_send_status(modem_url, &session_id, to).await {
                Ok(SendStatus::Pending) => {}
                Ok(done) => return done,
                Err(e) => {
                    warn!("Could not read SMS send status: {}", e);
                    // The session may have expired.
                    if let Ok((fresh, _)) = get_session_info(modem_url).await {
                        session_id = fresh;
                    }
                }
            }
        }
    };
    tokio::time::timeout(policy.poll_timeout, poll)
        .await
        .unwrap_or(SendStatus::Pending)
}

/// SIM state reported by `/api/pin/status`. The modem uses a numeric code;
/// only `SIM_READY` means the card is usable.
///
/// 255 no SIM, 256 CPIN error, 257 ready, 258 PIN disabled,
/// 259 PIN checking, 260 PIN required, 261 PUK required.
pub const SIM_READY: i32 = 257;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename = "response")]
struct PinStatusResponse {
    #[serde(rename = "SimState")]
    sim_state: i32,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename = "response")]
struct MonitoringStatusResponse {
    /// Signal bars, 0-5. Zero means no usable signal.
    ///
    /// Deserialized as a string because the modem emits an empty element
    /// rather than a value for fields it has nothing to report -- an `i32`
    /// here fails to parse exactly when the modem is unhealthy.
    #[serde(rename = "SignalIcon", default)]
    signal_icon: Option<String>,
}

impl MonitoringStatusResponse {
    fn signal_bars(&self) -> Option<i32> {
        self.signal_icon.as_deref()?.trim().parse().ok()
    }
}

/// Health of the modem and the SIM in it.
///
/// Separate from whether an SMS send succeeds: a send only happens when an
/// alert fires, which may be weeks apart, so a modem that has silently stopped
/// working would otherwise go unnoticed until the moment it is needed.
#[derive(Debug, Clone, PartialEq)]
pub struct ModemHealth {
    pub sim_state: i32,
    pub signal_bars: i32,
}

impl ModemHealth {
    pub fn sim_ready(&self) -> bool {
        self.sim_state == SIM_READY
    }

    /// Registered on a network, as opposed to merely having an unlocked SIM.
    pub fn has_signal(&self) -> bool {
        self.signal_bars > 0
    }
}

/// Queries SIM and signal state. Requires a session, like every other
/// authenticated endpoint on this modem.
pub async fn get_modem_health(modem_url: &str) -> Result<ModemHealth, Error> {
    let (session_id, token) = get_session_info(modem_url).await?;

    let client = HttpClient::builder()
        .timeout(std::time::Duration::new(10, 0))
        .build()?;

    let get = |path: &str| {
        client
            .get(format!("{}{}", modem_url, path))
            .header("Cookie", format!("SessionID={}", session_id))
            .header("__RequestVerificationToken", token.clone())
            .send()
    };

    let pin_text = get("/api/pin/status").await?.text().await?;
    let pin: PinStatusResponse = from_str(&pin_text)
        .map_err(|_| Error::Other(format!("Unexpected /api/pin/status response: {}", pin_text)))?;

    // Signal is secondary: a locked SIM has no signal, and reporting the SIM
    // state is more useful than failing the whole probe.
    let signal_bars = match get("/api/monitoring/status").await {
        Ok(resp) => match resp.text().await {
            Ok(text) => from_str::<MonitoringStatusResponse>(&text)
                .ok()
                .and_then(|s| s.signal_bars())
                .unwrap_or(0),
            Err(_) => 0,
        },
        Err(_) => 0,
    };

    Ok(ModemHealth {
        sim_state: pin.sim_state,
        signal_bars,
    })
}

#[cfg(test)]
mod health_tests {
    use super::*;

    #[test]
    fn test_parse_pin_status() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><response>
            <SimState>257</SimState><PinOptState>258</PinOptState>
            <SimPinTimes>3</SimPinTimes><SimPukTimes>10</SimPukTimes></response>"#;
        let parsed: PinStatusResponse = from_str(xml).unwrap();
        assert_eq!(parsed.sim_state, SIM_READY);
    }

    #[test]
    fn test_parse_pin_status_locked() {
        // The state the modem sat in, unnoticed, from 2026-07-19 to 2026-07-27.
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><response>
            <SimState>260</SimState><SimPinTimes>3</SimPinTimes></response>"#;
        let parsed: PinStatusResponse = from_str(xml).unwrap();
        assert_eq!(parsed.sim_state, 260);
        assert!(
            !ModemHealth {
                sim_state: parsed.sim_state,
                signal_bars: 0
            }
            .sim_ready()
        );
    }

    #[test]
    fn test_parse_monitoring_status() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><response>
            <ConnectionStatus>901</ConnectionStatus><SignalIcon>4</SignalIcon>
            <SimStatus>1</SimStatus></response>"#;
        let parsed: MonitoringStatusResponse = from_str(xml).unwrap();
        assert_eq!(parsed.signal_bars(), Some(4));
    }

    #[test]
    fn test_parse_monitoring_status_empty_signal() {
        // The modem returns an empty element rather than 0 when unregistered.
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><response>
            <SignalIcon></SignalIcon></response>"#;
        let parsed: MonitoringStatusResponse = from_str(xml).unwrap();
        assert_eq!(parsed.signal_bars(), None);
    }

    #[test]
    fn test_health_predicates() {
        let ok = ModemHealth {
            sim_state: SIM_READY,
            signal_bars: 4,
        };
        assert!(ok.sim_ready() && ok.has_signal());

        let locked = ModemHealth {
            sim_state: 260,
            signal_bars: 0,
        };
        assert!(!locked.sim_ready() && !locked.has_signal());

        // Unlocked but not yet registered -- the state right after a reboot.
        let unregistered = ModemHealth {
            sim_state: SIM_READY,
            signal_bars: 0,
        };
        assert!(unregistered.sim_ready() && !unregistered.has_signal());
    }
}

#[cfg(test)]
mod send_status_tests {
    use super::*;

    fn status(xml: &str, to: &str) -> SendStatus {
        from_str::<SendStatusResponse>(xml).unwrap().status_for(to)
    }

    #[test]
    fn test_parse_send_status() {
        // Shape of the real responses, seen on an E3372 on 2026-12-30.
        let failed = r#"<?xml version="1.0" encoding="utf-8"?><response><Phone></Phone><SucPhone></SucPhone><FailPhone>+447700900123</FailPhone><TotalCount>1</TotalCount><CurIndex>1</CurIndex></response>"#;
        let sent = r#"<?xml version="1.0" encoding="utf-8"?><response><Phone></Phone><SucPhone>+447700900123</SucPhone><FailPhone></FailPhone><TotalCount>1</TotalCount><CurIndex>1</CurIndex></response>"#;
        let sending = r#"<response><Phone>+447700900123</Phone><SucPhone></SucPhone><FailPhone></FailPhone><TotalCount>1</TotalCount><CurIndex>1</CurIndex></response>"#;
        assert_eq!(status(failed, "+447700900123"), SendStatus::Failed);
        assert_eq!(status(sent, "+44 7700 900123"), SendStatus::Sent);
        assert_eq!(status(sent, "07700900123"), SendStatus::Sent);
        assert_eq!(status(sending, "+447700900123"), SendStatus::Pending);
        // Left over from a send to someone else.
        assert_eq!(status(sent, "+447700900456"), SendStatus::Pending);
    }
}

// The fake modem needs axum, which only the server feature pulls in.
#[cfg(all(test, feature = "server"))]
pub(crate) mod send_tests {
    use super::*;
    use axum::{
        Router,
        extract::State,
        routing::{get, post},
    };
    use std::sync::{Arc, Mutex};

    pub(crate) const TO: &str = "+447700900123";

    /// Each send takes the next scripted result; the last one repeats.
    #[derive(Clone)]
    pub(crate) struct FakeModem {
        script: Arc<Vec<&'static str>>,
        sends: Arc<Mutex<usize>>,
    }

    impl FakeModem {
        pub(crate) async fn start(script: &[&'static str]) -> (String, Self) {
            let modem = FakeModem {
                script: Arc::new(script.to_vec()),
                sends: Arc::new(Mutex::new(0)),
            };
            let app = Router::new()
                .route(
                    "/api/webserver/SesTokInfo",
                    get(|| async {
                        "<response><SesInfo>SessionID=s</SesInfo><TokInfo>t</TokInfo></response>"
                    }),
                )
                .route(
                    "/api/sms/send-sms",
                    post(|State(m): State<FakeModem>| async move {
                        *m.sends.lock().unwrap() += 1;
                        "<response>OK</response>"
                    }),
                )
                .route(
                    "/api/sms/send-status",
                    get(|State(m): State<FakeModem>| async move {
                        let n = *m.sends.lock().unwrap();
                        let (suc, fail) = match m.script[(n - 1).min(m.script.len() - 1)] {
                            "sent" => (TO, ""),
                            "failed" => ("", TO),
                            "error" => {
                                return "<error><code>125002</code><message></message></error>"
                                    .to_string();
                            }
                            _ => ("", ""),
                        };
                        format!(
                            "<response><Phone></Phone><SucPhone>{suc}</SucPhone>\
                             <FailPhone>{fail}</FailPhone></response>"
                        )
                    }),
                )
                .with_state(modem.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (url, modem)
        }

        pub(crate) fn sends(&self) -> usize {
            *self.sends.lock().unwrap()
        }
    }

    pub(crate) fn fast_policy() -> SendPolicy {
        SendPolicy {
            poll_interval: Duration::from_millis(5),
            poll_timeout: Duration::from_millis(300),
            retry_delays: vec![Duration::from_millis(5); 2],
        }
    }

    async fn run(script: &[&'static str]) -> (Result<SendOutcome, Error>, usize) {
        let (url, modem) = FakeModem::start(script).await;
        let result = send_sms_confirmed(&url, TO, "hi", &fast_policy()).await;
        (result, modem.sends())
    }

    #[tokio::test]
    async fn test_confirmed_first_time() {
        let (result, sends) = run(&["sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent { attempts: 1 });
        assert_eq!(sends, 1);
    }

    #[tokio::test]
    async fn test_failure_is_retried() {
        let (result, sends) = run(&["failed", "sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent { attempts: 2 });
        assert_eq!(sends, 2);
    }

    #[tokio::test]
    async fn test_gives_up_after_all_retries() {
        let (result, sends) = run(&["failed"]).await;
        assert!(matches!(result, Err(Error::SendFailed { attempts: 3 })));
        assert_eq!(sends, 3);
    }

    #[tokio::test]
    async fn test_unknown_result_is_not_retried() {
        // Retrying could deliver the same message twice.
        for script in ["pending", "error"] {
            let (result, sends) = run(&[script]).await;
            assert_eq!(result.unwrap(), SendOutcome::Unconfirmed { attempts: 1 });
            assert_eq!(sends, 1, "{script}");
        }
    }
}
