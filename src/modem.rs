use quick_xml::de::from_str;
use quick_xml::se::to_string;
use reqwest::Client as HttpClient;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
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
    /// The message was handed over but the reply was lost or unreadable, so the
    /// modem may or may not have accepted it. Never retry this.
    SubmissionUnknown(String),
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
            Error::SubmissionUnknown(msg) => {
                write!(f, "Unknown whether the modem accepted the SMS: {}", msg)
            }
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
    /// Messages on this page, not in the whole box.
    #[serde(rename = "Count")]
    pub count: i32,
    #[serde(rename = "Messages")]
    pub messages: SmsMessages,
}

/// Parameters for fetching the SMS list.
pub struct SmsListParams {
    /// Starts at 1.
    pub page_index: i32,
    pub box_type: BoxType,
    pub sort_type: SortType,
    pub read_count: u32,
    pub ascending: bool,
    pub unread_preferred: bool,
}

/// Encodes text the way the modem wants it: UTF-8, but with characters beyond
/// U+FFFF, such as most emoji, as two surrogates of three bytes each (CESU-8).
///
/// Tested on an E3372 (firmware 22.200.05.00.00) in December 2026: it cuts such
/// a character in proper UTF-8 down to 16 bits, so U+1F600 becomes U+F600. It
/// rejects surrogates written as XML character references.
fn to_modem_encoding(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        let mut buffer = [0; 4];
        if c.len_utf8() < 4 {
            bytes.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
            continue;
        }
        for unit in c.encode_utf16(&mut [0; 2]) {
            bytes.extend([
                0xE0 | (*unit >> 12) as u8,
                0x80 | (*unit >> 6 & 0x3F) as u8,
                0x80 | (*unit & 0x3F) as u8,
            ]);
        }
    }
    bytes
}

/// The reverse of [`to_modem_encoding`]. Proper UTF-8 is left as it is.
fn from_modem_encoding(bytes: &[u8]) -> String {
    let mut utf8 = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some((&first, tail)) = rest.split_first() {
        if let [
            0xED,
            a @ 0xA0..=0xAF,
            b @ 0x80..=0xBF,
            0xED,
            c @ 0xB0..=0xBF,
            d @ 0x80..=0xBF,
            ..,
        ] = *rest
        {
            let unit =
                |high: u8, low: u8| 0xD000 | u16::from(high & 0x3F) << 6 | u16::from(low & 0x3F);
            if let Some(Ok(c)) = char::decode_utf16([unit(a, b), unit(c, d)]).next() {
                utf8.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                rest = &rest[6..];
                continue;
            }
        }
        utf8.push(first);
        rest = tail;
    }
    String::from_utf8_lossy(&utf8).into_owned()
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

/// Timing for [`Modem::send_sms_confirmed`].
#[derive(Debug, Clone)]
pub struct SendPolicy {
    /// Delay between status checks once the send is in progress. Checks are more
    /// frequent before that.
    pub poll_interval: Duration,
    /// How long to wait for a result before giving up on knowing. Without a
    /// signal an E3372 takes up to 41 s to report a failure, so this must be longer.
    pub poll_timeout: Duration,
    /// Pause before each retry. Its length is the number of retries.
    pub retry_delays: Vec<Duration>,
}

impl Default for SendPolicy {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(500),
            poll_timeout: Duration::from_secs(90),
            retry_delays: vec![Duration::from_secs(5), Duration::from_secs(15)],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SendOutcome {
    /// The modem reported the message as sent. This means the network took it,
    /// not that the phone received it.
    Sent,
    /// The message was handed to the modem but no result could be read in time.
    /// It may not even be known whether the modem accepted it.
    Unconfirmed,
}

/// What came of [`Modem::send_sms_confirmed`].
#[derive(Debug)]
pub struct SendReport {
    /// How often the message was handed to the modem, whatever the result.
    pub attempts: u32,
    pub result: Result<SendOutcome, Error>,
}

/// Delay between status checks until the send is seen in progress.
const START_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// A final result of one send.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SendResult {
    Sent,
    Failed,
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

/// An open session, which every request but the first needs.
struct Session {
    id: String,
    token: String,
}

impl Session {
    fn cookie(&self) -> String {
        format!("SessionID={}", self.id)
    }
}

fn post(client: &HttpClient, url: String, session: &Session) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("Cookie", session.cookie())
        .header("X-Requested-With", "XMLHttpRequest")
        .header("__RequestVerificationToken", &session.token)
        .header("Content-Type", "text/xml")
}

/// A modem and the connections to it.
///
/// Make one per physical modem and clone it for each user. Clones share the
/// connections and take turns sending, but separately made ones do not.
#[derive(Clone)]
pub struct Modem {
    url: String,
    client: HttpClient,
    /// Only for handing over an SMS. It opens a new connection each time. A
    /// kept one may be closed by the modem just as it is used again, and then
    /// it is not known whether the SMS was submitted.
    send_client: HttpClient,
    /// The modem reports only the status of its latest send, so a send and its
    /// confirmation must not overlap with another one.
    ///
    /// This covers only clones of the same `Modem`. Another program sending through the same
    /// modem at the same time, including a second `smser` without
    /// `--remote-url`, can cause a wrong result. The README tells users not to
    /// do that.
    send_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Modem {
    /// `url` is the base address, such as `http://192.168.8.1`.
    ///
    /// Fails only if the HTTP client cannot be set up, not if the modem is
    /// unreachable.
    pub fn new(url: &str) -> Result<Self, Error> {
        let builder = || HttpClient::builder().timeout(Duration::from_secs(10));
        Ok(Self {
            url: url.to_string(),
            // An E3372 closes a connection that was idle for 10 s.
            client: builder()
                .pool_idle_timeout(Duration::from_secs(5))
                .build()?,
            send_client: builder().pool_max_idle_per_host(0).build()?,
            send_lock: Arc::default(),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.url
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.url, path)
    }

    /// Fetches the session ID and token from the modem.
    async fn session(&self) -> Result<Session, Error> {
        self.open_session()
            .await
            .map_err(|e| Error::SessionUnavailable(Box::new(e)))
    }

    async fn open_session(&self) -> Result<Session, Error> {
        let response = self
            .client
            .get(self.url("/api/webserver/SesTokInfo"))
            .send()
            .await?;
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
                Ok(Session {
                    id: session_id,
                    token: info.token,
                })
            }
            Err(_) => {
                let error_response: Result<ModemErrorResponse, _> = from_str(&response_text);
                match error_response {
                    Ok(err) => Err(Error::ModemError {
                        code: err.code,
                        message: err.message,
                    }),
                    // The reply may hold a session, so leave it out.
                    Err(_) => Err(Error::Other(format!(
                        "unexpected reply of {} bytes",
                        response_text.len()
                    ))),
                }
            }
        }
    }

    /// Fetches the SMS list from the modem.
    pub async fn sms_list(&self, params: SmsListParams) -> Result<SmsListResponse, Error> {
        let session = self.session().await?;

        let sms_list_request = SmsListRequest {
            page_index: params.page_index,
            read_count: params.read_count,
            box_type: params.box_type,
            sort_type: params.sort_type,
            ascending: if params.ascending { 1 } else { 0 },
            unread_preferred: if params.unread_preferred { 1 } else { 0 },
        };

        let xml_payload = to_string(&sms_list_request)?;

        let response = post(&self.client, self.url("/api/sms/sms-list"), &session)
            .body(xml_payload)
            .send()
            .await?;

        let response_text = from_modem_encoding(&response.bytes().await?);

        match from_str::<SmsListResponse>(&response_text) {
            Ok(sms_list_response) => Ok(sms_list_response),
            Err(e) => {
                let error_response: Result<ModemErrorResponse, _> = from_str(&response_text);
                match error_response {
                    Ok(err) => Err(Error::ModemError {
                        code: err.code,
                        message: err.message,
                    }),
                    // The reply holds messages, so it must not end up in the error.
                    Err(_) => Err(Error::Other(format!(
                        "Failed to get SMS list: unexpected reply of {} bytes: {}",
                        response_text.len(),
                        e
                    ))),
                }
            }
        }
    }

    /// Hands an SMS to the modem.
    ///
    /// `Ok` only means the modem *accepted* the message. It sends asynchronously
    /// and may still fail; use [`Modem::send_sms_confirmed`] to find out.
    async fn send_sms(&self, session: &Session, to: &str, message: &str) -> Result<(), Error> {
        let to_clean: String = to.chars().filter(|c| !c.is_whitespace()).collect();

        let sms_request = SmsRequest {
            index: -1,
            phones: Phones {
                phone: vec![to_clean],
            },
            sca: "".to_string(),
            content: message.to_string(),
            // UTF-16 units, as in the modem's own web page. An E3372 ignores it:
            // even with 1 it sends the whole message.
            length: message.encode_utf16().count() as i32,
            reserved: -1,
            date: -1,
        };

        let xml_payload = to_string(&sms_request)?;

        let response = post(&self.send_client, self.url("/api/sms/send-sms"), session)
            .body(to_modem_encoding(&xml_payload))
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() || e.is_builder() {
                    Error::ReqwestError(e)
                } else {
                    Error::SubmissionUnknown(e.to_string())
                }
            })?;

        let response_text = response
            .text()
            .await
            .map_err(|e| Error::SubmissionUnknown(e.to_string()))?;

        if response_text.contains("<response>OK</response>") {
            Ok(())
        } else {
            let error_response: Result<ModemErrorResponse, _> = from_str(&response_text);
            match error_response {
                Ok(err) => Err(Error::ModemError {
                    code: err.code,
                    message: err.message,
                }),
                Err(_) => Err(Error::SubmissionUnknown(format!(
                    "unexpected reply of {} bytes",
                    response_text.len()
                ))),
            }
        }
    }

    async fn send_status(&self, session: &Session, to: &str) -> Result<SendStatus, Error> {
        let text = self
            .client
            .get(self.url("/api/sms/send-status"))
            .timeout(Duration::from_secs(5))
            .header("Cookie", session.cookie())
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
        let response: SendStatusResponse = from_str(&text)?;
        Ok(response.status_for(to))
    }

    /// Sends an SMS, waits for the modem to report the result, and retries if it
    /// failed.
    ///
    /// Only a failure *reported by the modem* is retried. If the result is unknown
    /// the message may well have gone out, and retrying would send it twice.
    pub async fn send_sms_confirmed(
        &self,
        to: &str,
        message: &str,
        policy: &SendPolicy,
    ) -> SendReport {
        let mut attempts = 0;
        let result = self
            .send_with_retries(to, message, policy, &mut attempts)
            .await;
        SendReport { attempts, result }
    }

    async fn send_with_retries(
        &self,
        to: &str,
        message: &str,
        policy: &SendPolicy,
        attempts: &mut u32,
    ) -> Result<SendOutcome, Error> {
        let mut retry_delays = policy.retry_delays.iter();
        loop {
            // The lock is released between attempts so others can send.
            let status = {
                let _guard = self.send_lock.lock().await;
                let session = self.session().await?;
                // An earlier send to this number that is still in progress, after we
                // stopped waiting for it, would look like this one.
                let idle = match self.send_status(&session, to).await {
                    Ok(status) => status != SendStatus::Sending,
                    Err(e) => {
                        warn!("Could not read SMS send status before sending: {}", e);
                        false
                    }
                };
                *attempts += 1;
                let submitted = match self.send_sms(&session, to, message).await {
                    // The send status can still settle what became of it.
                    Err(e @ Error::SubmissionUnknown(_)) => {
                        warn!("{}", e);
                        Ok(())
                    }
                    other => other,
                };
                match submitted {
                    Ok(()) if idle => self.wait_for_result(session, to, policy).await,
                    Ok(()) => None,
                    // An earlier attempt is known to have failed, so report that
                    // rather than the rejection.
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

    /// Polls until the modem reports a result for this send. `None` means it never
    /// did, or that the result might be left over from an earlier send.
    ///
    /// The modem keeps showing the previous result until it starts on the new
    /// message, and that may be for the same number. So a result only counts once
    /// this send was seen in progress. Recorded on an E3372 (firmware
    /// 22.200.05.00.00) in December 2026: the old result is replaced within 0.3 s.
    /// The message is then in progress for 3 s or more if it is sent, and for 6 to
    /// 41 s if there is no signal, but one of those failures took less than 0.5 s.
    /// Hence the fast polling at first.
    async fn wait_for_result(
        &self,
        mut session: Session,
        to: &str,
        policy: &SendPolicy,
    ) -> Option<SendResult> {
        let poll = async {
            let mut seen_sending = false;
            loop {
                match self.send_status(&session, to).await {
                    Ok(SendStatus::Sending) => seen_sending = true,
                    Ok(SendStatus::Sent) if seen_sending => return SendResult::Sent,
                    Ok(SendStatus::Failed) if seen_sending => return SendResult::Failed,
                    Ok(_) => {}
                    Err(e) => {
                        warn!("Could not read SMS send status: {}", e);
                        // The session may have expired.
                        if let Ok(fresh) = self.session().await {
                            session = fresh;
                        }
                    }
                }
                tokio::time::sleep(if seen_sending {
                    policy.poll_interval
                } else {
                    policy.poll_interval.min(START_POLL_INTERVAL)
                })
                .await;
            }
        };
        tokio::time::timeout(policy.poll_timeout, poll).await.ok()
    }

    /// Queries SIM and signal state. Requires a session, like every other
    /// authenticated endpoint on this modem.
    pub async fn health(&self) -> Result<ModemHealth, Error> {
        let session = self.session().await?;

        let get = |path: &str| {
            self.client
                .get(self.url(path))
                .header("Cookie", session.cookie())
                .header("__RequestVerificationToken", &session.token)
                .send()
        };

        let pin_text = get("/api/pin/status").await?.text().await?;
        let pin: PinStatusResponse = from_str(&pin_text)
            .map_err(|_| Error::Other("Unexpected /api/pin/status response".to_string()))?;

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
}

#[cfg(test)]
mod health_tests {
    use super::*;

    #[tokio::test]
    async fn test_unreachable_modem() {
        // Nothing listens here.
        let modem = Modem::new("http://127.0.0.1:1").unwrap();
        let params = SmsListParams {
            page_index: 1,
            box_type: BoxType::LocalInbox,
            sort_type: SortType::Date,
            read_count: 20,
            ascending: false,
            unread_preferred: false,
        };
        let report = modem
            .send_sms_confirmed("+447700900123", "hi", &SendPolicy::default())
            .await;
        assert_eq!(report.attempts, 0);
        for error in [
            modem.sms_list(params).await.unwrap_err(),
            modem.health().await.unwrap_err(),
            report.result.unwrap_err(),
        ] {
            assert!(matches!(error, Error::SessionUnavailable(_)), "{error}");
        }
    }

    #[test]
    fn test_modem_encoding() {
        // The bytes an E3372 took and gave back for this emoji.
        let emoji = b"\xED\xA0\xBD\xED\xB8\x80";
        assert_eq!(to_modem_encoding("😀"), emoji);
        assert_eq!(from_modem_encoding(emoji), "😀");

        for text in [
            "",
            "plain",
            "£5 café 한 \u{ffff}",
            "a😀b👍🏽",
            "\u{10000}\u{10ffff}",
        ] {
            assert_eq!(from_modem_encoding(&to_modem_encoding(text)), text);
            assert_eq!(from_modem_encoding(text.as_bytes()), text);
        }
        // A broken pair cannot be decoded, but must not swallow what follows.
        for (broken, kept) in [
            (&b"a\xED\xA0XYZ"[..], "aXYZ"),
            (b"a\xED\xA0X\xED\xB8\x80b", "aXb"),
            (b"a\xED\xA0\xBD\xED\xB8Xb", "aXb"),
            (b"a\xED\xA0\xBDb", "ab"),
            (b"a\xED\xA0\xBD\xED\xB8", "a"),
            (b"a\xED\xB8\x80b", "ab"),
        ] {
            let text = from_modem_encoding(broken);
            assert!(text.contains(char::REPLACEMENT_CHARACTER), "{text}");
            assert_eq!(text.replace(char::REPLACEMENT_CHARACTER, ""), kept);
        }
    }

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
const NOT_A_STATUS: [&str; 3] = [
    "<error><code>125002</code></error>",
    "<response/>",
    "<html>Unavailable</html>",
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

    #[test]
    fn test_other_replies_are_not_a_status() {
        for body in super::NOT_A_STATUS {
            assert!(from_str::<SendStatusResponse>(body).is_err(), "{body}");
        }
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
    use std::time::Instant;

    pub(crate) const TO: &str = "+447700900123";

    /// Each send takes the next scripted step; the last one repeats.
    ///
    /// - `sent`, `failed`: as the real modem does it. The previous status stays
    ///   for a moment, then the send is in progress, then the result is there.
    /// - `sent, unseen`, `failed, unseen`: the same, but never in progress.
    /// - `brief failed`: in progress from 150 to 450 ms after the send, by the
    ///   clock instead of by the number of status reads.
    /// - `stuck`: accepted, but the previous status never changes.
    /// - `pending`: in progress for ever.
    /// - `error`: accepted, but the status cannot be read.
    /// - `rejected`: the modem refuses the message.
    /// - `lost`, `lost, sent`: the reply to the send is not the modem's. The
    ///   message was dropped, or goes out as for `sent`.
    /// - `no session`: no session can be opened for this send.
    #[derive(Clone)]
    pub(crate) struct FakeModem(Arc<Mutex<FakeState>>);

    struct FakeState {
        script: Vec<&'static str>,
        /// Steps taken, including rejected ones.
        sends: usize,
        /// What the next status reads show: `sending`, `sent`, `failed`, `503`,
        /// a whole reply, or nothing. The last one stays.
        shown: VecDeque<&'static str>,
        /// When a `brief failed` send started.
        brief: Option<Instant>,
    }

    impl FakeState {
        fn step(&self) -> &'static str {
            self.script[self.sends.min(self.script.len() - 1)]
        }

        fn session(&self) -> &'static str {
            if self.step() == "no session" {
                return "unavailable";
            }
            "<response><SesInfo>SessionID=s</SesInfo><TokInfo>t</TokInfo></response>"
        }

        fn send(&mut self) -> &'static str {
            let step = self.step();
            self.sends += 1;
            self.shown.extend(match step {
                "rejected" => return "<error><code>113018</code><message></message></error>",
                "sent" => vec!["sending", "sent"],
                "failed" => vec!["sending", "failed"],
                "sent, unseen" => vec!["sent"],
                "failed, unseen" => vec!["failed"],
                "stuck" => vec![],
                "lost" => return "SECRET",
                "lost, sent" => {
                    self.shown.extend(["sending", "sent"]);
                    return "SECRET";
                }
                "brief failed" => {
                    self.brief = Some(Instant::now());
                    vec![]
                }
                "pending" => vec!["sending"],
                "error" => vec!["<error><code>125002</code><message></message></error>"],
                other => panic!("unknown step {other}"),
            });
            "<response>OK</response>"
        }

        fn status(&mut self) -> (StatusCode, String) {
            let mut shown = self.shown[0];
            if let Some(start) = self.brief {
                match start.elapsed().as_millis() {
                    0..150 => {}
                    150..450 => shown = "sending",
                    _ => shown = "failed",
                }
            }
            if self.shown.len() > 1 {
                self.shown.pop_front();
            }
            let (code, sending, suc, fail) = match shown {
                "sending" => (StatusCode::OK, TO, "", ""),
                "sent" => (StatusCode::OK, "", TO, ""),
                "failed" => (StatusCode::OK, "", "", TO),
                "" => (StatusCode::OK, "", "", ""),
                // Must not count, even though it looks like a send in progress.
                "503" => (StatusCode::SERVICE_UNAVAILABLE, TO, "", ""),
                body => return (StatusCode::OK, body.to_string()),
            };
            let body = format!(
                "<response><Phone>{sending}</Phone><SucPhone>{suc}</SucPhone>\
                 <FailPhone>{fail}</FailPhone></response>"
            );
            (code, body)
        }
    }

    impl FakeModem {
        pub(crate) async fn start(script: &[&'static str]) -> (String, Self) {
            Self::start_after(&[""], script).await
        }

        /// Starts with `shown` as the status before the first send.
        async fn start_after(shown: &[&'static str], script: &[&'static str]) -> (String, Self) {
            let modem = FakeModem(Arc::new(Mutex::new(FakeState {
                script: script.to_vec(),
                sends: 0,
                shown: shown.iter().copied().collect(),
                brief: None,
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
                .with_state(modem.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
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
        shown: &[&'static str],
        script: &[&'static str],
    ) -> (Result<SendOutcome, Error>, u32) {
        let (url, modem) = FakeModem::start_after(shown, script).await;
        let report = Modem::new(&url)
            .unwrap()
            .send_sms_confirmed(TO, "hi", &fast_policy())
            .await;
        assert_eq!(report.attempts as usize, modem.sends());
        (report.result, report.attempts)
    }

    async fn run(script: &[&'static str]) -> (Result<SendOutcome, Error>, u32) {
        run_after(&[""], script).await
    }

    #[tokio::test]
    async fn test_result_does_not_depend_on_the_previous_one() {
        for previous in ["", "sent", "failed"] {
            for (script, expected) in [
                (vec!["sent"], 1),
                (vec!["failed", "sent"], 2),
                (vec!["failed", "failed", "sent"], 3),
            ] {
                let (result, attempts) = run_after(&[previous], &script).await;
                let case = format!("{previous:?}, {script:?}");
                assert_eq!(result.unwrap(), SendOutcome::Sent, "{case}");
                assert_eq!(attempts, expected, "{case}");
            }
        }
    }

    #[tokio::test]
    async fn test_gives_up_after_all_retries() {
        let (result, attempts) = run(&["failed"]).await;
        assert!(matches!(result, Err(Error::SendFailed { attempts: 3 })));
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn test_brief_send_is_not_missed() {
        let (url, _) = FakeModem::start_after(&["failed"], &["brief failed"]).await;
        let policy = SendPolicy {
            poll_timeout: Duration::from_secs(3),
            retry_delays: vec![],
            ..SendPolicy::default()
        };
        let report = Modem::new(&url)
            .unwrap()
            .send_sms_confirmed(TO, "hi", &policy)
            .await;
        assert!(matches!(
            report.result,
            Err(Error::SendFailed { attempts: 1 })
        ));
    }

    #[tokio::test]
    async fn test_unknown_result_is_not_retried() {
        // Retrying could deliver the same message twice. A result that was never
        // preceded by this send being in progress may be an old one.
        for previous in ["", "sent", "failed"] {
            for step in [
                "pending",
                "error",
                "stuck",
                "lost",
                "sent, unseen",
                "failed, unseen",
            ] {
                let (result, attempts) = run_after(&[previous], &[step]).await;
                let case = format!("{previous:?}, {step}");
                assert_eq!(result.unwrap(), SendOutcome::Unconfirmed, "{case}");
                assert_eq!(attempts, 1, "{case}");
            }
        }
    }

    #[tokio::test]
    async fn test_lost_reply_is_settled_by_the_send_status() {
        let (result, attempts) = run(&["lost, sent"]).await;
        assert_eq!(result.unwrap(), SendOutcome::Sent);
        assert_eq!(attempts, 1);
    }

    /// Answers every request with `reply`, or hangs up if there is none.
    async fn raw_modem(reply: Option<&'static str>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let _ = socket.read(&mut request).await;
                if let Some(body) = reply {
                    let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n";
                    let len = body.len();
                    let text = format!("{head}Content-Length: {len}\r\n\r\n{body}");
                    let _ = socket.write_all(text.as_bytes()).await;
                }
            }
        });
        url
    }

    #[tokio::test]
    async fn test_dropped_connection_is_not_a_definite_failure() {
        let url = raw_modem(None).await;
        let result = Modem::new(&url)
            .unwrap()
            .send_sms(&session(), TO, "hi")
            .await;
        assert!(
            matches!(result, Err(Error::SubmissionUnknown(_))),
            "{result:?}"
        );

        // Never connected, so nothing was submitted.
        let result = Modem::new("http://127.0.0.1:1")
            .unwrap()
            .send_sms(&session(), TO, "hi")
            .await;
        assert!(matches!(result, Err(Error::ReqwestError(_))), "{result:?}");
    }

    fn session() -> Session {
        Session {
            id: "s".to_string(),
            token: "t".to_string(),
        }
    }

    #[tokio::test]
    async fn test_only_reads_share_a_connection() {
        use axum::extract::ConnectInfo;
        use std::collections::HashSet;
        use std::net::SocketAddr;
        type Peers = Arc<Mutex<HashSet<SocketAddr>>>;

        let (reads, sends) = (Peers::default(), Peers::default());
        let app = Router::new()
            .route(
                "/api/webserver/SesTokInfo",
                get(
                    |State(p): State<Peers>, ConnectInfo(a): ConnectInfo<_>| async move {
                        p.lock().unwrap().insert(a);
                        "<response><SesInfo>SessionID=s</SesInfo><TokInfo>t</TokInfo></response>"
                    },
                )
                .with_state(reads.clone()),
            )
            .route(
                "/api/sms/send-sms",
                post(
                    |State(p): State<Peers>, ConnectInfo(a): ConnectInfo<_>| async move {
                        p.lock().unwrap().insert(a);
                        "<response>OK</response>"
                    },
                )
                .with_state(sends.clone()),
            )
            .into_make_service_with_connect_info::<SocketAddr>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let modem = Modem::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        for _ in 0..3 {
            let session = modem.clone().session().await.unwrap();
            modem.send_sms(&session, TO, "hi").await.unwrap();
        }
        let (reads, sends) = (reads.lock().unwrap(), sends.lock().unwrap());
        assert_eq!((reads.len(), sends.len()), (1, 3));
        assert!(reads.is_disjoint(&sends));
    }

    #[tokio::test]
    async fn test_clones_take_turns_sending() {
        /// When each SMS was submitted. It is in progress for `BUSY`.
        type Sends = Arc<Mutex<Vec<Instant>>>;
        const BUSY: Duration = Duration::from_millis(100);

        let sends = Sends::default();
        let app = Router::new()
            .route(
                "/api/webserver/SesTokInfo",
                get(|| async {
                    "<response><SesInfo>SessionID=s</SesInfo><TokInfo>t</TokInfo></response>"
                }),
            )
            .route(
                "/api/sms/send-sms",
                post(|State(sends): State<Sends>| async move {
                    sends.lock().unwrap().push(Instant::now());
                    "<response>OK</response>"
                }),
            )
            .route(
                "/api/sms/send-status",
                get(|State(sends): State<Sends>| async move {
                    let (sending, sent) = match sends.lock().unwrap().last() {
                        Some(start) if start.elapsed() < BUSY => (TO, ""),
                        Some(_) => ("", TO),
                        None => ("", ""),
                    };
                    format!(
                        "<response><Phone>{sending}</Phone><SucPhone>{sent}</SucPhone>\
                         <FailPhone></FailPhone></response>"
                    )
                }),
            )
            .with_state(sends.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let modem = Modem::new(&url).unwrap();
        let (clone, policy) = (modem.clone(), fast_policy());
        let (a, b) = tokio::join!(
            modem.send_sms_confirmed(TO, "a", &policy),
            clone.send_sms_confirmed(TO, "b", &policy),
        );
        for report in [a, b] {
            assert!(matches!(report.result, Ok(SendOutcome::Sent)));
        }
        let sends = sends.lock().unwrap();
        assert_eq!(sends.len(), 2);
        // The second one waited for the result of the first.
        assert!(sends[1] - sends[0] >= BUSY);
    }

    #[tokio::test]
    async fn test_errors_do_not_quote_the_reply() {
        let url = raw_modem(Some("<response><Content>SECRET</Content></response>")).await;
        let params = SmsListParams {
            page_index: 1,
            box_type: BoxType::LocalInbox,
            sort_type: SortType::Date,
            read_count: 20,
            ascending: false,
            unread_preferred: true,
        };
        for error in [
            Modem::new(&url).unwrap().session().await.err().unwrap(),
            Modem::new(&url)
                .unwrap()
                .sms_list(params)
                .await
                .unwrap_err(),
            Modem::new(&url)
                .unwrap()
                .send_sms(&session(), TO, "hi")
                .await
                .unwrap_err(),
        ] {
            let text = format!("{error} {error:?}");
            assert!(!text.contains("SECRET"), "{text}");
        }
    }

    #[tokio::test]
    async fn test_unreadable_status_does_not_refresh_an_old_result() {
        for previous in ["sent", "failed"] {
            for bad in NOT_A_STATUS.into_iter().chain(["503"]) {
                // The first read is the one before the send.
                for shown in [vec![bad, previous], vec![previous, bad, previous]] {
                    let (result, attempts) = run_after(&shown, &["stuck"]).await;
                    assert_eq!(result.unwrap(), SendOutcome::Unconfirmed, "{shown:?}");
                    assert_eq!(attempts, 1, "{shown:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn test_earlier_send_still_in_progress_is_not_mistaken_for_this_one() {
        for result in ["sent", "failed"] {
            let shown = ["sending", "sending", result];
            let (result, attempts) = run_after(&shown, &["stuck"]).await;
            assert_eq!(result.unwrap(), SendOutcome::Unconfirmed);
            assert_eq!(attempts, 1);
        }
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
}
