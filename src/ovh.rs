//! OVH API client and per-account record updates.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use ureq::Agent;

use crate::config::{Account, Credentials, Strategy};
use crate::log;
use crate::util::{encode_component, lock, redact};

const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordStatus {
    Updated,
    Unchanged,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubdomainStatus {
    Updated,
    Unchanged,
    NotFound,
    Partial,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefreshStatus {
    Ok,
    Failed,
    NotNeeded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccountStatus {
    Success,
    Partial,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordResult {
    pub record_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_target: Option<String>,
    pub status: RecordStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SubdomainResult {
    pub domain: String,
    pub subdomain: String,
    pub status: SubdomainStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<RecordResult>>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DomainResult {
    pub domain: String,
    pub refresh: RefreshStatus,
    pub subdomains: Vec<SubdomainResult>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccountResult {
    pub status: AccountStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub domains: Vec<DomainResult>,
}

/// Signed access to the OVH API. Every error it returns is already redacted.
struct Client {
    agent: Agent,
    credentials: Credentials,
    secrets: Vec<String>,
    /// OVH time and the local instant it was read at. Signatures derive from this pair and not
    /// from the wall clock: a router without a battery-backed clock boots with a wrong date, and
    /// NTP then moves it. Each sync reads it again, because the local clock drifts and stops while
    /// a virtual machine is paused.
    clock: Mutex<Option<(i64, Instant)>>,
}

impl Client {
    fn new(agent: Agent, account: &Account) -> Self {
        let credentials = account.credentials.clone();
        let mut secrets = vec![
            credentials.app_key.clone(),
            credentials.app_secret.clone(),
            credentials.consumer_key.clone(),
        ];
        secrets.extend(account.token.clone());
        Self { agent, credentials, secrets, clock: Mutex::new(None) }
    }

    /// Calls the API. `query` goes in the URL and `body` is sent as JSON.
    fn request<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: Option<Value>,
    ) -> Result<T, String> {
        let deadline = Instant::now() + self.credentials.timeout;
        self.timestamp(deadline)
            .and_then(|time| {
                let url = format!("{}{path}{query}", self.credentials.api_url);
                let body = body.map(|body| body.to_string()).unwrap_or_default();
                self.send(method, &url, body, Some(time), deadline)
            })
            .and_then(|value| {
                serde_json::from_value(value).map_err(|_| "unexpected response from OVH".into())
            })
            .map_err(|detail| {
                redact(&format!("OVH API Error [{method} {path}]: {detail}"), &self.secrets)
            })
    }

    fn forget_time(&self) {
        *lock(&self.clock) = None;
    }

    /// Current time according to OVH, in seconds.
    fn timestamp(&self, deadline: Instant) -> Result<i64, String> {
        let mut clock = lock(&self.clock);
        if let Some((time, read_at)) = *clock {
            return Ok(time + read_at.elapsed().as_secs() as i64);
        }
        let url = format!("{}/auth/time", self.credentials.api_url);
        let time = self
            .send("GET", &url, String::new(), None, deadline)
            .and_then(|value| value.as_i64().ok_or_else(|| "unexpected response".into()))
            .map_err(|err| format!("could not read the OVH API time: {err}"))?;
        *clock = Some((time, Instant::now()));
        Ok(time)
    }

    fn send(
        &self,
        method: &str,
        url: &str,
        body: String,
        signed_at: Option<i64>,
        deadline: Instant,
    ) -> Result<Value, String> {
        let keys = &self.credentials;
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(url)
            .header("Content-Type", "application/json")
            .header("X-Ovh-Application", &keys.app_key);
        if let Some(time) = signed_at {
            let signature = sign(&keys.app_secret, &keys.consumer_key, method, url, &body, time);
            request = request
                .header("X-Ovh-Timestamp", time)
                .header("X-Ovh-Consumer", &keys.consumer_key)
                .header("X-Ovh-Signature", signature);
        }

        // The timeout covers the whole exchange, body included: a response that stalls halfway
        // must not block the updater.
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        let failed = |err: ureq::Error| match err {
            ureq::Error::Timeout(_) => {
                format!("no response after {} ms", keys.timeout.as_millis())
            }
            err => err.to_string(),
        };
        let invalid = |err: axum::http::Error| err.to_string();

        // An empty body is still sent as one: `()` would turn the refresh into a chunked POST.
        let mut response = if method == "GET" {
            let request = request.body(()).map_err(invalid)?;
            let request = self.agent.configure_request(request).timeout_global(Some(left)).build();
            self.agent.run(request)
        } else {
            let request = request.body(body).map_err(invalid)?;
            let request = self.agent.configure_request(request).timeout_global(Some(left)).build();
            self.agent.run(request)
        }
        .map_err(failed)?;

        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_string()
            .map_err(failed)?;
        let value = serde_json::from_str::<Value>(&text);

        if status != 200 {
            let message = value.ok().and_then(|value| Some(value["message"].as_str()?.to_owned()));
            return Err(match message {
                Some(message) => format!("{message} (HTTP {status})"),
                None => format!("HTTP {status}"),
            });
        }
        if text.is_empty() {
            return Ok(Value::Null);
        }
        value.map_err(|_| "the response is not JSON".into())
    }
}

fn sign(secret: &str, consumer: &str, method: &str, url: &str, body: &str, time: i64) -> String {
    let digest = Sha1::digest(format!("{secret}+{consumer}+{method}+{url}+{body}+{time}"));
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("$1${hex}")
}

pub struct OvhAccount {
    config: Account,
    client: Client,
}

impl OvhAccount {
    pub fn new(agent: Agent, config: Account) -> Self {
        Self { client: Client::new(agent, &config), config }
    }

    pub fn id(&self) -> &str {
        &self.config.id
    }

    /// Points every managed record to `ip`. Failures are part of the result.
    pub fn update(&self, ip: &str) -> AccountResult {
        log!(Info, "Updating account", account = self.id(), ip = ip);
        self.client.forget_time();
        let domains: Vec<_> = self
            .config
            .domains
            .iter()
            .map(|domain| {
                let subdomains: Vec<_> = domain
                    .subdomains
                    .iter()
                    .map(|sub| self.update_subdomain(&domain.name, sub, ip))
                    .collect();
                // OVH publishes changes only after a refresh. It is requested even if nothing
                // changed: an earlier PUT may have succeeded while its refresh failed, and then
                // the records look right but the published zone is stale.
                let refresh = if subdomains.is_empty() {
                    RefreshStatus::NotNeeded
                } else {
                    self.refresh(&domain.name)
                };
                DomainResult { domain: domain.name.clone(), refresh, subdomains }
            })
            .collect();
        AccountResult { status: summarize(&domains), error: None, domains }
    }

    fn refresh(&self, domain: &str) -> RefreshStatus {
        let path = format!("/domain/zone/{}/refresh", encode_component(domain));
        match self.client.request::<Value>("POST", &path, "", None) {
            Ok(_) => {
                log!(Info, "Zone refreshed", account = self.id(), domain = domain);
                RefreshStatus::Ok
            }
            Err(error) => {
                log!(
                    Error,
                    "Zone refresh failed",
                    account = self.id(),
                    domain = domain,
                    error = error
                );
                RefreshStatus::Failed
            }
        }
    }

    fn update_subdomain(&self, domain: &str, sub: &str, ip: &str) -> SubdomainResult {
        let (status, error, records) = self.update_records(domain, sub, ip);
        let label = if sub.is_empty() { "@" } else { sub };
        match (status, &error) {
            (SubdomainStatus::NotFound, _) => {
                log!(
                    Warn,
                    "No A record in OVH, skipped",
                    account = self.id(),
                    domain = domain,
                    sub = label
                );
            }
            (_, Some(error)) => {
                log!(
                    Error,
                    "Update failed",
                    account = self.id(),
                    domain = domain,
                    sub = label,
                    error = error
                );
            }
            _ => {}
        }
        SubdomainResult { domain: domain.into(), subdomain: sub.into(), status, error, records }
    }

    fn update_records(
        &self,
        domain: &str,
        sub: &str,
        ip: &str,
    ) -> (SubdomainStatus, Option<String>, Option<Vec<RecordResult>>) {
        let records_path = format!("/domain/zone/{}/record", encode_component(domain));
        // `subDomain` is sent even when empty: without it OVH lists every A record of the zone.
        let query = format!("?fieldType=A&subDomain={}", encode_component(sub));
        let ids: Vec<u64> =
            match self.client.request::<Option<_>>("GET", &records_path, &query, None) {
                Ok(ids) => ids.unwrap_or_default(),
                Err(error) => return (SubdomainStatus::Failed, Some(error), None),
            };

        let mut matched = Vec::new();
        let mut results = Vec::new();
        for record_id in ids {
            let path = format!("{records_path}/{record_id}");
            match self.client.request::<Value>("GET", &path, "", None) {
                Ok(record) => {
                    // Never touch a record of another name, whatever the filter returned.
                    let name = record["subDomain"].as_str().unwrap_or_default();
                    if name.to_lowercase() != sub.to_lowercase() {
                        log!(
                            Warn,
                            "Ignoring a record of another subdomain",
                            account = self.id(),
                            domain = domain,
                            sub = sub,
                            record = record_id,
                            found = name
                        );
                        continue;
                    }
                    matched.push((record_id, record["target"].as_str().map(str::to_owned)));
                }
                Err(error) => {
                    log!(
                        Error,
                        "Cannot read record",
                        account = self.id(),
                        record = record_id,
                        error = error
                    );
                    results.push(failed(record_id, None, error));
                }
            }
        }

        let unreadable = results.len();
        if matched.is_empty() {
            return if unreadable > 0 {
                let error = format!("Could not read {unreadable} A record(s)");
                (SubdomainStatus::Failed, Some(error), Some(results))
            } else {
                (SubdomainStatus::NotFound, None, None)
            };
        }

        match self.config.strategy {
            Strategy::Fail if unreadable > 0 => {
                let error =
                    format!("Could not read {unreadable} A record(s); expected exactly one");
                return (SubdomainStatus::Failed, Some(error), Some(results));
            }
            Strategy::Fail if matched.len() != 1 => {
                let error = format!("Expected exactly one A record, found {}", matched.len());
                return (SubdomainStatus::Failed, Some(error), Some(results));
            }
            Strategy::Single if matched.len() > 1 => {
                log!(
                    Warn,
                    "Several A records, updating only the first",
                    account = self.id(),
                    domain = domain,
                    sub = sub,
                    count = matched.len()
                );
                matched.truncate(1);
            }
            _ => {}
        }

        for (record_id, previous_target) in matched {
            if previous_target.as_deref() == Some(ip) {
                results.push(RecordResult {
                    record_id,
                    previous_target,
                    status: RecordStatus::Unchanged,
                    error: None,
                });
                continue;
            }
            let path = format!("{records_path}/{record_id}");
            let body = json!({ "target": ip });
            results.push(match self.client.request::<Value>("PUT", &path, "", Some(body)) {
                Ok(_) => {
                    log!(
                        Info,
                        "Record updated",
                        account = self.id(),
                        domain = domain,
                        sub = sub,
                        record = record_id,
                        old = previous_target,
                        new = ip
                    );
                    RecordResult {
                        record_id,
                        previous_target,
                        status: RecordStatus::Updated,
                        error: None,
                    }
                }
                Err(error) => {
                    log!(
                        Error,
                        "Cannot update record",
                        account = self.id(),
                        record = record_id,
                        error = error
                    );
                    failed(record_id, previous_target, error)
                }
            });
        }

        let count = |status| results.iter().filter(|result| result.status == status).count();
        let (failures, updated) = (count(RecordStatus::Failed), count(RecordStatus::Updated));
        let status = match (failures, updated) {
            (0, 0) => SubdomainStatus::Unchanged,
            (0, _) => SubdomainStatus::Updated,
            _ if failures == results.len() => SubdomainStatus::Failed,
            _ => SubdomainStatus::Partial,
        };
        let error =
            (failures > 0).then(|| format!("{failures} of {} records failed", results.len()));
        (status, error, Some(results))
    }
}

/// A failed PUT keeps the previous target, so the UI can show which value is still published.
fn failed(record_id: u64, previous_target: Option<String>, error: String) -> RecordResult {
    RecordResult { record_id, previous_target, status: RecordStatus::Failed, error: Some(error) }
}

fn summarize(domains: &[DomainResult]) -> AccountStatus {
    let (mut good, mut bad, mut partial) = (0, 0, 0);
    for subdomain in domains.iter().flat_map(|domain| &domain.subdomains) {
        match subdomain.status {
            SubdomainStatus::Updated | SubdomainStatus::Unchanged => good += 1,
            SubdomainStatus::Partial => partial += 1,
            SubdomainStatus::Failed | SubdomainStatus::NotFound => bad += 1,
        }
    }
    let refresh_failed = domains.iter().any(|domain| domain.refresh == RefreshStatus::Failed);
    match (good, bad, partial) {
        (_, 0, 0) if refresh_failed => AccountStatus::Partial,
        (_, 0, 0) => AccountStatus::Success,
        (0, _, 0) => AccountStatus::Failed,
        _ => AccountStatus::Partial,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_like_the_official_clients() {
        // Expected value computed with `sha1sum`.
        assert_eq!(
            sign("secret", "consumer", "GET", "https://eu.api.ovh.com/1.0/me", "", 1_700_000_000),
            "$1$2454d9ee4dbfbfce344ab6fd9c5f4c918a3b238b"
        );
    }
}
