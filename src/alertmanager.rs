use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Deserialize, Serialize)]
pub struct AlertManagerWebhook {
    pub version: String,
    #[serde(rename = "groupKey")]
    pub group_key: String,
    pub status: String,
    pub receiver: String,
    #[serde(rename = "groupLabels")]
    pub group_labels: HashMap<String, String>,
    #[serde(rename = "commonLabels")]
    pub common_labels: HashMap<String, String>,
    #[serde(rename = "commonAnnotations")]
    pub common_annotations: HashMap<String, String>,
    #[serde(rename = "externalURL")]
    pub external_url: String,
    pub alerts: Vec<Alert>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Alert {
    pub status: String,
    pub labels: HashMap<String, String>,
    pub annotations: HashMap<String, String>,
    #[serde(rename = "startsAt")]
    pub starts_at: String,
    #[serde(rename = "endsAt")]
    pub ends_at: String,
    #[serde(rename = "generatorURL")]
    pub generator_url: String,
    pub fingerprint: String,
}

pub fn format_alert_message(webhook: &AlertManagerWebhook) -> String {
    // Format: "FIRING: AlertName (Severity) - Summary"
    // We'll take the first alert or summarize.
    // SMS length is limited (160 chars typically, but multipart is supported).
    // Let's try to be concise.

    let status = webhook.status.to_uppercase();

    // Common fields are missing when the alerts in a group differ, for example
    // when each summary names its host. Take them from one alert then. A firing
    // group can also hold resolved alerts; those do not count.
    let mut alerts = webhook.alerts.iter().filter(|a| a.status == webhook.status);
    let first = alerts.next();
    let label = |name: &str| {
        webhook
            .common_labels
            .get(name)
            .or_else(|| first?.labels.get(name))
    };
    let summary = |annotations: &HashMap<String, String>| {
        ["summary", "description", "message"]
            .iter()
            .find_map(|name| annotations.get(*name).cloned())
    };

    let alert_name = label("alertname").map_or("Unknown Alert", |s| s.as_str());
    let severity = label("severity").map_or("unknown", |s| s.as_str());
    let summary = summary(&webhook.common_annotations)
        .or_else(|| summary(&first?.annotations))
        .unwrap_or_else(|| "No summary".to_string());
    let more = match alerts.count() {
        0 => String::new(),
        n => format!(" (+{} more)", n),
    };

    format!(
        "{}: {} ({}) - {}{}",
        status, alert_name, severity, summary, more
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_alert() {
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
        let webhook: AlertManagerWebhook = serde_json::from_str(json).unwrap();
        let msg = format_alert_message(&webhook);
        assert_eq!(msg, "FIRING: TestAlert (critical) - Something is broken");
    }

    #[test]
    fn test_format_group_with_differing_summaries() {
        let alert = |status: &str, host: &str| {
            serde_json::json!({
                "status": status,
                "labels": {"alertname": "InstanceDown", "severity": "critical"},
                "annotations": {"summary": format!("{host} is down")},
                "startsAt": "", "endsAt": "", "generatorURL": "", "fingerprint": ""
            })
        };
        let group = |alerts: Vec<serde_json::Value>| {
            let webhook = serde_json::json!({
                "version": "4", "groupKey": "", "status": "firing", "receiver": "sms",
                "groupLabels": {}, "externalURL": "", "commonAnnotations": {},
                "commonLabels": {"alertname": "InstanceDown"},
                "alerts": alerts
            });
            format_alert_message(&serde_json::from_value(webhook).unwrap())
        };
        assert_eq!(
            group(vec![
                alert("resolved", "a"),
                alert("firing", "b"),
                alert("firing", "c")
            ]),
            "FIRING: InstanceDown (critical) - b is down (+1 more)"
        );
        assert_eq!(group(vec![]), "FIRING: InstanceDown (unknown) - No summary");
    }
}
