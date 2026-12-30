use quick_xml::de::from_str;
use quick_xml::se::to_string;
use reqwest::Client as HttpClient;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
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
/// `SucPhone` or `FailPhone`. Unused elements are present but empty, so none is
/// optional here: a reply without them is not a status, and must not pass for
/// one that says there is no result.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename = "response")]
struct SendStatusResponse {
    #[serde(rename = "Phone")]
    phone: String,
    #[serde(rename = "SucPhone")]
    suc_phone: String,
    #[serde(rename = "FailPhone")]
    fail_phone: String,
}

/// What the modem says about sending to one number.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SendStatus {
    /// Nothing about this number.
    Unrelated,
    Sending,
    Sent,
    Failed,
}

impl SendStatusResponse {
    fn status_for(&self, to: &str) -> SendStatus {
        let lists = |field: &str| field.split([',', ';']).any(|phone| same_number(phone, to));
        if lists(&self.phone) {
            SendStatus::Sending
        } else if lists(&self.fail_phone) {
            SendStatus::Failed
        } else if lists(&self.suc_phone) {
            SendStatus::Sent
        } else {
            SendStatus::Unrelated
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

async fn get_xml<T: serde::de::DeserializeOwned>(
    modem_url: &str,
    session_id: &str,
    path: &str,
) -> Result<T, Error> {
    let client = HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let text = client
        .get(format!("{}{}", modem_url, path))
        .header("Cookie", format!("SessionID={}", session_id))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    if let Ok(err) = from_str::<ModemErrorResponse>(&text) {
        return Err(Error::ModemError {
            code: err.code,
            message: err.message,
        });
    }
    Ok(from_str(&text)?)
}

async fn get_send_status(modem_url: &str, session_id: &str, to: &str) -> Result<SendStatus, Error> {
    let response: SendStatusResponse =
        get_xml(modem_url, session_id, "/api/sms/send-status").await?;
    Ok(response.status_for(to))
}

/// Timing for [`send_sms_confirmed`].
#[derive(Debug, Clone)]
pub struct SendPolicy {
    /// Delay between status checks.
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
    Sent,
    /// The modem accepted the message but no result could be read in time.
    Unconfirmed,
}

/// What came of [`send_sms_confirmed`].
#[derive(Debug)]
pub struct SendReport {
    /// How often the message was handed to the modem, whatever the result.
    pub attempts: u32,
    pub result: Result<SendOutcome, Error>,
}

/// Serialises sends, and remembers the recent ones per modem URL.
///
/// The modem reports only the status of its latest send, so a send and its
/// confirmation must not overlap with another one.
///
/// This covers one process only. Another program sending through the same modem
/// at the same time, including a second `smser` without `--remote-url`, can
/// cause a wrong result. The README tells users not to do that.
static SENDS: LazyLock<tokio::sync::Mutex<HashMap<String, Ledger>>> =
    LazyLock::new(Default::default);

/// How long after a send the modem may still report its result or file it. An
/// assumption: it only has to be longer than the real delay.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(600);

/// Messages the modem took that could still change its status or counts, and so
/// be mistaken for the result of a later send.
///
/// The modem can report a result before it counts the message, and can report
/// it after we stopped waiting.
#[derive(Debug, Default)]
struct Ledger {
    unsettled: Vec<Submission>,
    /// Messages in the outbox and drafts when last read.
    counted: Option<u32>,
}

#[derive(Debug)]
struct Submission {
    to: String,
    at: Instant,
    /// Whether its result was seen. It may still have to be counted.
    resolved: bool,
}

impl Ledger {
    /// Drops messages that have been counted since the last call, and those too
    /// old to matter.
    fn settle(&mut self, counts: Option<&SmsCounts>, now: Instant) {
        if let Some(counts) = counts {
            let total = counts.total();
            let filed = self.counted.map_or(0, |old| total.saturating_sub(old));
            for _ in 0..filed {
                // Which one was filed is unknown. Keep those without a result,
                // as they do more harm, then the oldest. Keeping newer ones
                // would let a single miscount live on for as long as there is
                // traffic, instead of ageing out.
                let resolved = self.unsettled.iter().rposition(|s| s.resolved);
                match resolved {
                    Some(i) => drop(self.unsettled.remove(i)),
                    None => drop(self.unsettled.pop()),
                }
            }
            self.counted = Some(total);
        }
        self.unsettled
            .retain(|s| now.saturating_duration_since(s.at) < SETTLE_TIMEOUT);
    }

    fn submitted(&mut self, to: &str, now: Instant) {
        self.unsettled.push(Submission {
            to: to.to_string(),
            at: now,
            resolved: false,
        });
    }

    /// Whether a result for `to` could still come from an earlier send.
    fn awaits_result(&self, to: &str) -> bool {
        self.unsettled
            .iter()
            .any(|s| !s.resolved && same_number(&s.to, to))
    }
}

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
) -> SendReport {
    let mut attempts = 0;
    let result = send_with_retries(modem_url, to, message, policy, &mut attempts).await;
    SendReport { attempts, result }
}

async fn send_with_retries(
    modem_url: &str,
    to: &str,
    message: &str,
    policy: &SendPolicy,
    attempts: &mut u32,
) -> Result<SendOutcome, Error> {
    let mut retry_delays = policy.retry_delays.iter();
    loop {
        // The lock is released between attempts so others can send.
        let status = {
            let mut sends = SENDS.lock().await;
            let ledger = sends.entry(modem_url.to_string()).or_default();
            let before = Baseline::read(modem_url, to, ledger).await;
            let (session_id, token) = get_session_info(modem_url)
                .await
                .map_err(|e| Error::SessionUnavailable(Box::new(e)))?;
            *attempts += 1;
            let sent = send_sms(modem_url, &session_id, &token, to, message, false).await;
            // On any other error the modem may still have taken the message.
            if !matches!(sent, Err(Error::ModemError { .. })) {
                ledger.submitted(to, Instant::now());
            }
            match sent {
                Ok(()) => {
                    let result = wait_for_result(modem_url, session_id, to, before, policy).await;
                    if let Some(submission) = ledger.unsettled.last_mut() {
                        submission.resolved = result.is_some();
                    }
                    result
                }
                // An earlier attempt is known to have failed, so report that
                // rather than a rejected request, which callers do not retry.
                Err(e @ Error::ModemError { .. }) if *attempts > 1 => {
                    warn!("Modem rejected the retry: {}", e);
                    return Err(Error::SendFailed {
                        attempts: *attempts,
                    });
                }
                Err(e) => return Err(e),
            }
        };
        match status {
            Some(SendResult::Sent) => return Ok(SendOutcome::Sent),
            None => {
                warn!("Modem did not report whether the SMS was sent; not retrying");
                return Ok(SendOutcome::Unconfirmed);
            }
            Some(SendResult::Failed) => match retry_delays.next() {
                Some(delay) => {
                    warn!(
                        "Modem failed to send the SMS (attempt {}), retrying in {:?}",
                        attempts, delay
                    );
                    tokio::time::sleep(*delay).await;
                }
                None => {
                    return Err(Error::SendFailed {
                        attempts: *attempts,
                    });
                }
            },
        }
    }
}

/// Message counts from `/api/sms/sms-count`. The modem files a message it sent
/// in the outbox and one it could not send in the drafts.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename = "response")]
struct SmsCounts {
    #[serde(rename = "LocalOutbox")]
    local_outbox: u32,
    #[serde(rename = "LocalDraft")]
    local_draft: u32,
    #[serde(rename = "SimOutbox", default)]
    sim_outbox: u32,
    #[serde(rename = "SimDraft", default)]
    sim_draft: u32,
}

impl SmsCounts {
    fn filed_as(&self, result: SendResult) -> u32 {
        match result {
            SendResult::Sent => self.local_outbox + self.sim_outbox,
            SendResult::Failed => self.local_draft + self.sim_draft,
        }
    }

    fn total(&self) -> u32 {
        self.filed_as(SendResult::Sent) + self.filed_as(SendResult::Failed)
    }
}

/// A final result of one send.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SendResult {
    Sent,
    Failed,
}

async fn get_sms_counts(modem_url: &str, session_id: &str) -> Result<SmsCounts, Error> {
    get_xml(modem_url, session_id, "/api/sms/sms-count").await
}

/// The modem's state just before a send, used to tell the result of that send
/// from one left over from an earlier message to the same number.
///
/// Anything that could not be read is `None`. That never stops a send, it only
/// makes its result harder to confirm.
#[derive(Debug, Default)]
struct Baseline {
    status: Option<SendStatus>,
    counts: Option<SmsCounts>,
    /// Earlier messages that may still be added to the counts.
    unfiled: u32,
    /// An earlier send to this number may still report its result, so a change
    /// of status proves nothing.
    awaits_earlier: bool,
}

impl Baseline {
    async fn read(modem_url: &str, to: &str, ledger: &mut Ledger) -> Self {
        let (status, counts) = match get_session_info(modem_url).await {
            Ok((session_id, _)) => (
                get_send_status(modem_url, &session_id, to).await.ok(),
                get_sms_counts(modem_url, &session_id).await.ok(),
            ),
            Err(_) => (None, None),
        };
        ledger.settle(counts.as_ref(), Instant::now());
        Self {
            status,
            counts,
            unfiled: ledger.unsettled.len() as u32,
            awaits_earlier: ledger.awaits_result(to),
        }
    }

    /// Whether a change from the status before the send must be due to it.
    fn status_is_usable(&self) -> bool {
        !self.awaits_earlier && !matches!(self.status, None | Some(SendStatus::Sending))
    }

    /// Whether more messages were filed with this result than earlier sends can
    /// account for, so that this send must be one of them.
    fn proves_filed(&self, result: SendResult, now: &SmsCounts) -> bool {
        self.counts.is_some_and(|before| {
            now.filed_as(result).saturating_sub(before.filed_as(result)) > self.unfiled
        })
    }
}

/// Polls until the modem reports a result for this send. `None` means it never
/// did, or that the result might belong to an earlier send.
async fn wait_for_result(
    modem_url: &str,
    mut session_id: String,
    to: &str,
    before: Baseline,
    policy: &SendPolicy,
) -> Option<SendResult> {
    let poll = async {
        // Whether this send was seen in progress, so that any result is its own.
        let mut seen_sending = false;
        loop {
            let result = match get_send_status(modem_url, &session_id, to).await {
                Ok(SendStatus::Sent) => Some((SendStatus::Sent, SendResult::Sent)),
                Ok(SendStatus::Failed) => Some((SendStatus::Failed, SendResult::Failed)),
                Ok(SendStatus::Sending) => {
                    // Unless it may be an earlier send that is in progress.
                    seen_sending = before.status_is_usable();
                    None
                }
                // Says nothing about this send, so an old result stays suspect.
                Ok(SendStatus::Unrelated) => None,
                Err(e) => {
                    warn!("Could not read SMS send status: {}", e);
                    // The session may have expired.
                    if let Ok((fresh, _)) = get_session_info(modem_url).await {
                        session_id = fresh;
                    }
                    None
                }
            };
            if let Some((status, result)) = result {
                let changed = before.status_is_usable() && before.status != Some(status);
                if seen_sending || changed {
                    return result;
                }
                if let Ok(counts) = get_sms_counts(modem_url, &session_id).await
                    && before.proves_filed(result, &counts)
                {
                    return result;
                }
            }
            tokio::time::sleep(policy.poll_interval).await;
        }
    };
    tokio::time::timeout(policy.poll_timeout, poll).await.ok()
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

/// Replies that must not be read as a send status.
#[cfg(test)]
const NOT_A_STATUS: [&str; 4] = [
    "<error><code>125002</code></error>",
    "<response/>",
    "<html>Unavailable</html>",
    "",
];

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
        assert_eq!(status(sending, "+447700900123"), SendStatus::Sending);
        // Left over from a send to someone else.
        assert_eq!(status(sent, "+447700900456"), SendStatus::Unrelated);
    }

    const NUMBER: &str = "+447700900123";

    fn counts(total: u32) -> SmsCounts {
        SmsCounts {
            local_outbox: total,
            local_draft: 0,
            sim_outbox: 0,
            sim_draft: 0,
        }
    }

    #[test]
    fn test_ledger_recovers_from_a_missed_count_under_traffic() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut ledger = Ledger::default();
        // The counts cannot be read before the first send.
        ledger.settle(None, at(0));
        ledger.submitted(NUMBER, at(0));
        ledger.unsettled[0].resolved = true;
        // Healthy sends every five minutes, each filed at once.
        for (i, expected) in [(1, 1), (2, 0), (3, 0), (4, 0)] {
            ledger.settle(Some(&counts(10 + i)), at(300 * u64::from(i)));
            assert_eq!(ledger.unsettled.len(), expected, "send {i}");
            ledger.submitted(NUMBER, at(300 * u64::from(i)));
            ledger.unsettled.last_mut().unwrap().resolved = true;
        }
    }

    #[test]
    fn test_ledger_keeps_counting_across_a_missed_read() {
        let now = Instant::now();
        let mut ledger = Ledger::default();
        ledger.settle(Some(&counts(10)), now);
        ledger.submitted(NUMBER, now);
        ledger.settle(None, now);
        ledger.submitted(NUMBER, now);
        ledger.settle(Some(&counts(11)), now);
        assert_eq!(ledger.unsettled.len(), 1);
        ledger.settle(Some(&counts(12)), now);
        assert!(ledger.unsettled.is_empty());
    }

    #[test]
    fn test_ledger_keeps_sends_without_a_result() {
        let now = Instant::now();
        let mut ledger = Ledger::default();
        ledger.settle(Some(&counts(10)), now);
        ledger.submitted(NUMBER, now);
        ledger.submitted(NUMBER, now);
        ledger.unsettled[1].resolved = true;
        // Either may have been filed.
        ledger.settle(Some(&counts(11)), now);
        assert!(ledger.awaits_result("07700 900123"));
        assert!(!ledger.awaits_result("+447700900456"));
        ledger.settle(None, now + SETTLE_TIMEOUT);
        assert!(!ledger.awaits_result(NUMBER));
    }

    #[test]
    fn test_other_replies_are_not_a_status() {
        for body in super::NOT_A_STATUS {
            assert!(from_str::<SendStatusResponse>(body).is_err(), "{body}");
        }
    }

    #[test]
    fn test_parse_sms_counts() {
        // Seen on an E3372 on 2026-12-30.
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><response><LocalUnread>26</LocalUnread><LocalInbox>35</LocalInbox><LocalOutbox>196</LocalOutbox><LocalDraft>14</LocalDraft><LocalDeleted>0</LocalDeleted><SimUnread>0</SimUnread><SimInbox>0</SimInbox><SimOutbox>0</SimOutbox><SimDraft>0</SimDraft><LocalMax>500</LocalMax><SimMax>20</SimMax><SimUsed>0</SimUsed><NewMsg>0</NewMsg></response>"#;
        let before: SmsCounts = from_str(xml).unwrap();
        assert_eq!((before.local_outbox, before.local_draft), (196, 14));
        assert_eq!(before.total(), 210);
        let after = SmsCounts {
            local_draft: 15,
            ..before
        };
        let mut baseline = Baseline {
            counts: Some(before),
            ..Default::default()
        };
        assert!(baseline.proves_filed(SendResult::Failed, &after));
        assert!(!baseline.proves_filed(SendResult::Sent, &after));
        // The new draft may be the earlier message.
        baseline.unfiled = 1;
        assert!(!baseline.proves_filed(SendResult::Failed, &after));
    }
}

// The fake modem needs axum, which only the server feature pulls in.
#[cfg(all(test, feature = "server"))]
pub(crate) mod send_tests {
    use super::*;
    use axum::{
        Router,
        extract::State,
        http::StatusCode,
        routing::{get, post},
    };
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    pub(crate) const TO: &str = "+447700900123";

    /// Each send takes the next scripted step; the last one repeats.
    ///
    /// - `sent`, `failed`: the result is there at once, with no pending phase.
    /// - `late sent`, `late failed`: the previous status stays up for a while.
    /// - `stuck`: accepted, but the previous status never changes.
    /// - `pending`: the previous status is cleared and no result follows.
    /// - `error`: accepted, but the status cannot be read.
    /// - `sent, filed late`, `failed, filed late`: the result is there at once,
    ///   but the counts follow only during the next send.
    /// - `sending, sent`: shown as in progress first, and never filed.
    /// - `sent, not filed`: no pending phase, and never filed.
    /// - `sending, sent late`: shown as in progress only after a while, then sent.
    /// - `rejected`: the modem refuses the message.
    /// - `no session`: no session can be opened for this send.
    #[derive(Clone)]
    pub(crate) struct FakeModem(Arc<Mutex<FakeState>>);

    struct FakeState {
        script: Vec<&'static str>,
        /// Steps taken, including rejected ones.
        sends: usize,
        /// Shown by send-status: `sending`, `sent`, `failed`, `error` or nothing.
        shown: &'static str,
        /// Result still to come, after this many more status reads.
        upcoming: Option<(&'static str, u32)>,
        /// Results still to be counted, after this many more count reads.
        unfiled: Vec<(&'static str, u32)>,
        /// How many of the next count reads fail.
        count_errors: u32,
        /// Bodies to answer the next status reads with, instead of the status.
        /// `503` is an HTTP error around an otherwise valid reply.
        replies: VecDeque<Option<&'static str>>,
        outbox: u32,
        drafts: u32,
    }

    impl FakeState {
        fn step(&self, n: usize) -> &'static str {
            self.script[n.min(self.script.len() - 1)]
        }

        fn finish(&mut self, result: &'static str) {
            self.shown = result;
            self.file(result);
        }

        fn file(&mut self, result: &str) {
            match result {
                "sent" => self.outbox += 1,
                "failed" => self.drafts += 1,
                _ => {}
            }
        }

        fn session(&self) -> &'static str {
            if self.step(self.sends) == "no session" {
                return "unavailable";
            }
            "<response><SesInfo>SessionID=s</SesInfo><TokInfo>t</TokInfo></response>"
        }

        fn send(&mut self) -> &'static str {
            let step = self.step(self.sends);
            self.sends += 1;
            match step {
                "rejected" => return "<error><code>113018</code><message></message></error>",
                "late sent" => self.upcoming = Some(("sent", 3)),
                "late failed" => self.upcoming = Some(("failed", 3)),
                "stuck" => {}
                "sent, filed late" => {
                    self.shown = "sent";
                    self.unfiled.push(("sent", 1));
                }
                "failed, filed late" => {
                    self.shown = "failed";
                    self.unfiled.push(("failed", 1));
                }
                "sent, not filed" => self.shown = "sent",
                "sending, sent" => {
                    self.shown = "sending";
                    self.upcoming = Some(("sent, not filed", 1));
                }
                "sending, sent late" => {
                    self.shown = "";
                    self.upcoming = Some(("sending", 2));
                }
                result => self.finish(result),
            }
            "<response>OK</response>"
        }

        fn status(&mut self) -> (StatusCode, String) {
            let mut code = StatusCode::OK;
            match self.replies.pop_front().flatten() {
                Some("503") => code = StatusCode::SERVICE_UNAVAILABLE,
                Some(body) => return (code, body.to_string()),
                None => {}
            }
            match self.upcoming.take() {
                Some(("sent, not filed", 0)) => self.shown = "sent",
                Some(("sending", 0)) => {
                    self.shown = "sending";
                    self.upcoming = Some(("sent", 1));
                }
                Some((result, 0)) => self.finish(result),
                Some((result, n)) => self.upcoming = Some((result, n - 1)),
                None => {}
            }
            let (sending, suc, fail) = match self.shown {
                "sending" => (TO, "", ""),
                "sent" => ("", TO, ""),
                "failed" => ("", "", TO),
                "error" => {
                    let body = "<error><code>125002</code><message></message></error>";
                    return (code, body.to_string());
                }
                _ => ("", "", ""),
            };
            // An HTTP error must not count, even if the body looks like a send
            // in progress.
            let sending = if code.is_success() { sending } else { TO };
            let body = format!(
                "<response><Phone>{sending}</Phone><SucPhone>{suc}</SucPhone>\
                 <FailPhone>{fail}</FailPhone></response>"
            );
            (code, body)
        }

        fn counts(&mut self) -> String {
            if self.count_errors > 0 {
                self.count_errors -= 1;
                return "<error><code>125002</code><message></message></error>".to_string();
            }
            for (result, reads) in std::mem::take(&mut self.unfiled) {
                match reads {
                    0 => self.file(result),
                    n => self.unfiled.push((result, n - 1)),
                }
            }
            format!(
                "<response><LocalOutbox>{}</LocalOutbox><LocalDraft>{}</LocalDraft></response>",
                self.outbox, self.drafts
            )
        }
    }

    impl FakeModem {
        pub(crate) async fn start(script: &[&'static str]) -> (String, Self) {
            Self::start_after("", script).await
        }

        /// Starts with `previous` left over from an earlier send to `TO`.
        async fn start_after(previous: &'static str, script: &[&'static str]) -> (String, Self) {
            let modem = FakeModem(Arc::new(Mutex::new(FakeState {
                script: script.to_vec(),
                sends: 0,
                shown: previous,
                upcoming: None,
                unfiled: Vec::new(),
                count_errors: 0,
                replies: VecDeque::new(),
                outbox: 196,
                drafts: 14,
            })));
            let app = Router::new()
                .route(
                    "/api/webserver/SesTokInfo",
                    get(|State(m): State<FakeModem>| async move { m.0.lock().unwrap().session() }),
                )
                .route(
                    "/api/sms/send-sms",
                    post(|State(m): State<FakeModem>| async move { m.0.lock().unwrap().send() }),
                )
                .route(
                    "/api/sms/send-status",
                    get(|State(m): State<FakeModem>| async move { m.0.lock().unwrap().status() }),
                )
                .route(
                    "/api/sms/sms-count",
                    get(|State(m): State<FakeModem>| async move { m.0.lock().unwrap().counts() }),
                )
                .with_state(modem.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            // An earlier test may have used the same port.
            SENDS.lock().await.remove(&url);
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (url, modem)
        }

        fn sends(&self) -> usize {
            self.0.lock().unwrap().sends
        }
    }

    pub(crate) fn fast_policy() -> SendPolicy {
        SendPolicy {
            poll_interval: Duration::from_millis(5),
            poll_timeout: Duration::from_millis(300),
            retry_delays: vec![Duration::from_millis(5); 2],
        }
    }

    /// Returns the result and checks that `attempts` matches what the modem saw.
    async fn run_after(
        previous: &'static str,
        script: &[&'static str],
    ) -> (Result<SendOutcome, Error>, u32) {
        let (url, modem) = FakeModem::start_after(previous, script).await;
        let report = send_sms_confirmed(&url, TO, "hi", &fast_policy()).await;
        assert_eq!(report.attempts as usize, modem.sends());
        (report.result, report.attempts)
    }

    async fn run(script: &[&'static str]) -> (Result<SendOutcome, Error>, u32) {
        run_after("", script).await
    }

    #[tokio::test]
    async fn test_confirmed_first_time() {
        let (result, attempts) = run(&["sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent);
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn test_failure_is_retried() {
        let (result, attempts) = run(&["failed", "sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent);
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn test_gives_up_after_all_retries() {
        // Every retry follows a failure to the same number and never shows a
        // pending phase, so only the draft count proves the result is new.
        let (result, attempts) = run(&["failed"]).await;
        assert!(matches!(result, Err(Error::SendFailed { attempts: 3 })));
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn test_unknown_result_is_not_retried() {
        // Retrying could deliver the same message twice.
        for script in ["pending", "error"] {
            let (result, attempts) = run(&[script]).await;
            assert_eq!(result.unwrap(), SendOutcome::Unconfirmed, "{script}");
            assert_eq!(attempts, 1, "{script}");
        }
    }

    #[tokio::test]
    async fn test_leftover_result_is_not_trusted() {
        for previous in ["sent", "failed"] {
            let (result, attempts) = run_after(previous, &["stuck"]).await;
            assert_eq!(result.unwrap(), SendOutcome::Unconfirmed, "{previous}");
            assert_eq!(attempts, 1, "{previous}");
        }
    }

    #[tokio::test]
    async fn test_leftover_success_does_not_hide_failure() {
        let (result, attempts) = run_after("sent", &["late failed", "sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent);
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn test_leftover_failure_does_not_cause_duplicate() {
        let (result, attempts) = run_after("failed", &["late sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent);
        assert_eq!(attempts, 1);
        // The same during a retry sequence.
        let (result, attempts) = run(&["failed", "late sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent);
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn test_repeated_success_without_pending_phase() {
        let (result, attempts) = run_after("sent", &["sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent);
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn test_attempts_survive_a_later_error() {
        let (result, attempts) = run(&["failed", "failed", "no session"]).await;
        assert!(matches!(result, Err(Error::SessionUnavailable(_))));
        assert_eq!(attempts, 2);

        let (result, attempts) = run(&["failed", "rejected"]).await;
        assert!(matches!(result, Err(Error::SendFailed { attempts: 2 })));
        assert_eq!(attempts, 2);

        // Rejected outright: nothing was tried before, so report it as it is.
        let (result, attempts) = run(&["rejected"]).await;
        assert!(matches!(result, Err(Error::ModemError { .. })));
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn test_unreadable_status_does_not_refresh_a_leftover() {
        for previous in ["sent", "failed"] {
            for bad in NOT_A_STATUS.into_iter().chain(["503"]) {
                // The first status read is the baseline.
                for replies in [vec![Some(bad)], vec![None, Some(bad)]] {
                    let case = format!("{previous}, {replies:?}");
                    let (url, modem) = FakeModem::start_after(previous, &["stuck"]).await;
                    modem.0.lock().unwrap().replies = replies.into();
                    let report = send_sms_confirmed(&url, TO, "hi", &fast_policy()).await;
                    assert_eq!(report.result.unwrap(), SendOutcome::Unconfirmed, "{case}");
                    assert_eq!(modem.sends(), 1, "{case}");
                }
            }
        }
    }

    #[tokio::test]
    async fn test_late_filing_does_not_confirm_the_next_send() {
        // A success filed during the next send must not confirm that one.
        let (url, modem) = FakeModem::start(&["sent, filed late", "stuck"]).await;
        let first = send_sms_confirmed(&url, TO, "one", &fast_policy()).await;
        assert_eq!(first.result.unwrap(), SendOutcome::Sent);
        let second = send_sms_confirmed(&url, TO, "two", &fast_policy()).await;
        assert_eq!(second.result.unwrap(), SendOutcome::Unconfirmed);
        assert_eq!(modem.0.lock().unwrap().outbox, 197);

        // A failure filed during the retry must not cause another retry.
        let (result, attempts) = run(&["failed, filed late", "stuck"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Unconfirmed);
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn test_result_is_found_despite_late_filing() {
        let (result, attempts) = run(&["failed, filed late", "failed", "sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent);
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn test_result_after_sending_phase_is_trusted() {
        let (result, attempts) = run_after("sent", &["sending, sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent);
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn test_result_of_a_send_still_in_progress_is_not_trusted() {
        let (result, attempts) = run_after("sending", &["sent, not filed"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Unconfirmed);
        assert_eq!(attempts, 1);
    }

    /// Gives up after one status read, before a late result is there.
    fn impatient_policy() -> SendPolicy {
        SendPolicy {
            poll_interval: Duration::from_secs(1),
            ..fast_policy()
        }
    }

    #[tokio::test]
    async fn test_result_after_timeout_does_not_count_for_the_next_send() {
        for late in ["late sent", "late failed", "sending, sent late"] {
            let (url, modem) = FakeModem::start(&[late, "stuck"]).await;
            let first = send_sms_confirmed(&url, TO, "one", &impatient_policy()).await;
            assert_eq!(first.result.unwrap(), SendOutcome::Unconfirmed, "{late}");
            let second = send_sms_confirmed(&url, TO, "two", &fast_policy()).await;
            assert_eq!(second.result.unwrap(), SendOutcome::Unconfirmed, "{late}");
            assert_eq!(second.attempts, 1, "{late}");
            assert_eq!(modem.sends(), 2, "{late}");
            assert!(modem.0.lock().unwrap().upcoming.is_none(), "{late}");
        }
    }

    #[tokio::test]
    async fn test_send_after_timeout_is_confirmed_by_counts() {
        // Both are filed during the second send, so it must be one of them.
        let (url, _) = FakeModem::start(&["late sent", "sent"]).await;
        let first = send_sms_confirmed(&url, TO, "one", &impatient_policy()).await;
        assert_eq!(first.result.unwrap(), SendOutcome::Unconfirmed);
        let second = send_sms_confirmed(&url, TO, "two", &fast_policy()).await;
        assert_eq!(second.result.unwrap(), SendOutcome::Sent);
    }

    #[tokio::test]
    async fn test_missed_count_is_forgotten_under_traffic() {
        let (url, modem) = FakeModem::start_after("sent", &["sent"]).await;
        modem.0.lock().unwrap().count_errors = u32::MAX;
        let mut outcomes = Vec::new();
        for _ in 0..6 {
            let report = send_sms_confirmed(&url, TO, "hi", &fast_policy()).await;
            outcomes.push(report.result.unwrap());
            modem.0.lock().unwrap().count_errors = 0;
            // Five minutes pass.
            for s in &mut SENDS.lock().await.get_mut(&url).unwrap().unsettled {
                s.at -= Duration::from_secs(300);
            }
        }
        // Unsure for as long as the uncounted message may matter, no longer.
        assert_eq!(outcomes[0], SendOutcome::Unconfirmed);
        assert_eq!(outcomes[3..], [SendOutcome::Sent; 3], "{outcomes:?}");
    }
}
