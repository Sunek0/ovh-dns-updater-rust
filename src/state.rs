//! In-memory status shown by the UI: a snapshot plus a bounded history of events.
//!
//! The history only records news (updates, first checks, new or different errors, recoveries).
//! Nothing here knows about credentials.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::config::Config;
use crate::ovh::{RecordStatus, SubdomainResult, SubdomainStatus};
use crate::util::{iso, lock, now_ms};

const DEFAULT_EVENT_LIMIT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    Startup,
    Scheduler,
    Ondemand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Updated,
    Unchanged,
    Error,
    PublicIpChanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Partial,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum RecordState {
    Pending,
    Ok,
    Updated,
    Error,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub id: u64,
    pub timestamp: String,
    pub trigger: Trigger,
    pub account_id: Option<String>,
    pub domain: Option<String>,
    pub subdomain: Option<String>,
    pub fqdn: Option<String>,
    pub action: Action,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub message: Option<String>,
}

impl Event {
    fn new(at: i64, trigger: Trigger, action: Action) -> Self {
        Self {
            id: 0,
            timestamp: iso(at),
            trigger,
            account_id: None,
            domain: None,
            subdomain: None,
            fqdn: None,
            action,
            old_value: None,
            new_value: None,
            message: None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderFailure {
    pub provider: String,
    pub error: String,
}

#[derive(Clone, Debug, Default)]
pub struct EventFilter {
    pub limit: Option<usize>,
    pub offset: usize,
    pub account: Option<String>,
    pub domain: Option<String>,
    pub action: Option<Action>,
}

impl EventFilter {
    fn matches(&self, event: &Event) -> bool {
        self.account.as_ref().is_none_or(|account| event.account_id.as_ref() == Some(account))
            && self.domain.as_ref().is_none_or(|domain| event.domain.as_ref() == Some(domain))
            && self.action.is_none_or(|action| event.action == action)
    }
}

#[derive(Debug, Serialize)]
pub struct Events {
    pub events: Vec<Event>,
    pub total: usize,
}

#[derive(Clone, Debug, Serialize)]
struct CheckResult {
    status: CheckStatus,
    ip: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    generated_at: String,
    started_at: String,
    uptime_seconds: u64,
    initial_ip: Option<String>,
    current_ip: Option<String>,
    last_check_at: Option<String>,
    last_check_result: Option<CheckResult>,
    next_check_at: Option<String>,
    scheduler: SchedulerInfo,
    ondemand: OndemandInfo,
    ip_provider: ProviderInfo,
    counters: Counters,
    ui: UiInfo,
    accounts: Vec<AccountInfo>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SchedulerInfo {
    enabled: bool,
    interval_seconds: u64,
}

#[derive(Debug, Serialize)]
struct OndemandInfo {
    enabled: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProviderInfo {
    provider: Option<String>,
    last_detection_at: Option<String>,
    failures: Vec<ProviderFailure>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct Counters {
    checks: u64,
    updates: u64,
    errors: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UiInfo {
    refresh_seconds: u64,
    history_size: usize,
}

#[derive(Debug, Serialize)]
struct AccountInfo {
    id: String,
    domains: Vec<DomainInfo>,
}

#[derive(Debug, Serialize)]
struct DomainInfo {
    name: String,
    records: Vec<Record>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(skip)]
    account: String,
    #[serde(skip)]
    domain: String,
    fqdn: String,
    #[serde(rename = "type")]
    kind: &'static str,
    subdomain: String,
    initial_value: Option<String>,
    current_value: Option<String>,
    status: RecordState,
    last_checked_at: Option<String>,
    last_changed_at: Option<String>,
    last_error: Option<String>,
    /// Result of the last check, to tell news from repetition; `None` before the first one.
    #[serde(skip)]
    last_outcome: Option<Result<(), String>>,
}

pub struct StateStore {
    // Instants, because the wall clock of a router can jump by years once NTP answers.
    started: Instant,
    scheduler_interval: Option<Duration>,
    interval_seconds: u64,
    ondemand: bool,
    refresh_seconds: u64,
    history_size: usize,
    inner: Mutex<Inner>,
    changes: watch::Sender<()>,
}

struct Inner {
    /// Account ids with their domain names, in configuration order.
    layout: Vec<(String, Vec<String>)>,
    records: Vec<Record>,
    initial_ip: Option<String>,
    current_ip: Option<String>,
    last_check_at: Option<String>,
    last_check_result: Option<CheckResult>,
    next_check: Option<Instant>,
    provider: ProviderInfo,
    counters: Counters,
    // Ongoing problems already in the history, so each one is logged once.
    ip_problem: Option<String>,
    account_problems: HashMap<String, String>,
    zone_problems: HashMap<(String, String), String>,
    events: VecDeque<Event>,
    next_event_id: u64,
    history_size: usize,
}

impl Inner {
    fn push(&mut self, mut event: Event) {
        event.id = self.next_event_id;
        self.next_event_id += 1;
        if self.events.len() == self.history_size {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
}

impl StateStore {
    pub fn new(config: &Config) -> Self {
        let mut layout: Vec<(String, Vec<String>)> = Vec::new();
        let mut records: Vec<Record> = Vec::new();
        for account in config.accounts.iter().filter(|account| account.enabled) {
            let mut names: Vec<String> = Vec::new();
            for domain in &account.domains {
                if !names.contains(&domain.name) {
                    names.push(domain.name.clone());
                }
                for sub in &domain.subdomains {
                    let known = records.iter().any(|record| {
                        record.account == account.id
                            && record.domain == domain.name
                            && record.subdomain == *sub
                    });
                    if !known {
                        records.push(Record::new(&account.id, &domain.name, sub));
                    }
                }
            }
            layout.push((account.id.clone(), names));
        }

        Self {
            started: Instant::now(),
            scheduler_interval: config.scheduler.then_some(config.interval),
            interval_seconds: config.interval.as_secs(),
            ondemand: config.ondemand,
            refresh_seconds: config.refresh_seconds,
            history_size: config.history_size,
            inner: Mutex::new(Inner {
                layout,
                records,
                initial_ip: None,
                current_ip: None,
                last_check_at: None,
                last_check_result: None,
                next_check: None,
                provider: ProviderInfo::default(),
                counters: Counters::default(),
                ip_problem: None,
                account_problems: HashMap::new(),
                zone_problems: HashMap::new(),
                events: VecDeque::new(),
                next_event_id: 1,
                history_size: config.history_size,
            }),
            changes: watch::Sender::new(()),
        }
    }

    /// Wakes up on every change.
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    fn change(&self, apply: impl FnOnce(&mut Inner)) {
        apply(&mut lock(&self.inner));
        self.changes.send_replace(());
    }

    pub fn set_next_check(&self, at: Instant) {
        self.change(|inner| inner.next_check = Some(at));
    }

    pub fn record_ip_detection(&self, provider: Option<&str>, failures: Vec<ProviderFailure>) {
        self.change(|inner| {
            inner.provider = ProviderInfo {
                provider: provider.map(str::to_owned),
                last_detection_at: Some(iso(now_ms())),
                failures,
            };
        });
    }

    /// Records the outcome of finding out which address to publish.
    pub fn record_ip_check(&self, trigger: Trigger, result: Result<&str, &str>) {
        let at = now_ms();
        self.change(|inner| {
            inner.counters.checks += 1;
            inner.last_check_at = Some(iso(at));

            let ip = match result {
                Ok(ip) => ip.to_owned(),
                Err(error) => {
                    let error = Some(error.to_owned());
                    inner.counters.errors += 1;
                    inner.last_check_result = Some(CheckResult {
                        status: CheckStatus::Error,
                        ip: None,
                        error: error.clone(),
                    });
                    if inner.ip_problem != error {
                        inner.ip_problem = error.clone();
                        inner.push(Event {
                            message: error,
                            ..Event::new(at, trigger, Action::Error)
                        });
                    }
                    return;
                }
            };

            let previous = inner.current_ip.replace(ip.clone());
            inner.initial_ip.get_or_insert_with(|| ip.clone());
            inner.last_check_result =
                Some(CheckResult { status: CheckStatus::Ok, ip: Some(ip.clone()), error: None });
            let recovered = inner.ip_problem.take().is_some();

            if previous.as_ref().is_some_and(|previous| *previous != ip) {
                inner.push(Event {
                    old_value: previous,
                    new_value: Some(ip),
                    ..Event::new(at, trigger, Action::PublicIpChanged)
                });
            } else if recovered {
                inner.push(Event {
                    new_value: Some(ip),
                    message: Some("IP pública disponible de nuevo".into()),
                    ..Event::new(at, trigger, Action::Unchanged)
                });
            }
        });
    }

    pub fn record_subdomain(
        &self,
        trigger: Trigger,
        account: &str,
        ip: &str,
        result: &SubdomainResult,
    ) {
        let at = now_ms();
        let results = result.records.as_deref().unwrap_or_default();
        let previous =
            join_unique(results.iter().filter_map(|record| record.previous_target.as_deref()));
        let observed = join_unique(results.iter().filter_map(|record| match record.status {
            RecordStatus::Failed => record.previous_target.as_deref(),
            _ => Some(ip),
        }));
        let updated = results.iter().any(|record| record.status == RecordStatus::Updated);

        self.change(|inner| {
            let Some(record) = inner.records.iter_mut().find(|record| {
                record.account == account
                    && record.domain == result.domain
                    && record.subdomain == result.subdomain
            }) else {
                return;
            };

            if record.initial_value.is_none() {
                record.initial_value = previous.clone();
            }

            let outcome = match result.status {
                SubdomainStatus::Updated | SubdomainStatus::Unchanged => {
                    record.current_value = Some(ip.into());
                    Ok(())
                }
                SubdomainStatus::Partial => {
                    if observed.is_some() {
                        record.current_value = observed;
                    }
                    Err("No se pudieron actualizar todos los registros A")
                }
                SubdomainStatus::Failed => {
                    if record.current_value.is_none() {
                        record.current_value = observed;
                    }
                    Err("No se pudo actualizar el registro A")
                }
                SubdomainStatus::NotFound => Err("No se encontró el registro A en OVH"),
            }
            .map_err(|fallback| result.error.clone().unwrap_or_else(|| fallback.into()));

            let error = outcome.clone().err();
            let action = match &outcome {
                Err(_) => Action::Error,
                Ok(()) if updated => Action::Updated,
                Ok(()) => Action::Unchanged,
            };
            record.status = match action {
                Action::Error => RecordState::Error,
                Action::Updated => RecordState::Updated,
                _ => RecordState::Ok,
            };
            record.last_error = error.clone();
            record.last_checked_at = Some(iso(at));
            if updated {
                record.last_changed_at = record.last_checked_at.clone();
            }

            let last_outcome = record.last_outcome.replace(outcome.clone());
            let fqdn = record.fqdn.clone();

            inner.counters.updates += u64::from(updated);
            inner.counters.errors += u64::from(error.is_some());
            inner.account_problems.remove(account);

            if updated || last_outcome.as_ref() != Some(&outcome) {
                let recovered = !updated && error.is_none() && last_outcome.is_some();
                inner.push(Event {
                    account_id: Some(account.into()),
                    domain: Some(result.domain.clone()),
                    subdomain: Some(result.subdomain.clone()),
                    fqdn: Some(fqdn),
                    old_value: previous,
                    new_value: match result.status {
                        SubdomainStatus::Failed | SubdomainStatus::NotFound => None,
                        _ => Some(ip.into()),
                    },
                    message: if recovered {
                        Some("Recuperado tras un error".into())
                    } else {
                        error
                    },
                    ..Event::new(at, trigger, action)
                });
            }
        });
    }

    /// Records that a whole account could not be processed.
    pub fn record_account_error(&self, trigger: Trigger, account: &str, error: &str) {
        let at = now_ms();
        self.change(|inner| {
            for record in inner.records.iter_mut().filter(|record| record.account == account) {
                record.status = RecordState::Error;
                record.last_checked_at = Some(iso(at));
                record.last_error = Some(error.into());
                record.last_outcome = Some(Err(error.into()));
            }
            inner.counters.errors += 1;
            let known = inner.account_problems.insert(account.into(), error.into());
            if known.as_deref() != Some(error) {
                inner.push(Event {
                    account_id: Some(account.into()),
                    message: Some(error.into()),
                    ..Event::new(at, trigger, Action::Error)
                });
            }
        });
    }

    /// Records whether the changes of a zone were published.
    pub fn record_refresh(&self, trigger: Trigger, account: &str, domain: &str, ok: bool) {
        const FAILED: &str = "No se pudo refrescar la zona DNS en OVH";
        const RECOVERED: &str = "Zona DNS refrescada tras un error";
        let at = now_ms();
        let key = (account.to_owned(), domain.to_owned());
        let event = |action, message: &str| Event {
            account_id: Some(account.into()),
            domain: Some(domain.into()),
            message: Some(message.into()),
            ..Event::new(at, trigger, action)
        };

        self.change(|inner| {
            if ok {
                if inner.zone_problems.remove(&key).is_some() {
                    inner.push(event(Action::Unchanged, RECOVERED));
                }
                return;
            }

            // The values are stored in OVH but not published, so they must not look fine.
            for record in inner
                .records
                .iter_mut()
                .filter(|record| record.account == account && record.domain == domain)
            {
                record.status = RecordState::Error;
                record.last_checked_at = Some(iso(at));
                // A record that failed on its own keeps that error: it is the cause to look at.
                if !matches!(record.last_outcome, Some(Err(_))) {
                    record.last_error = Some(FAILED.into());
                }
            }
            inner.counters.errors += 1;
            if inner.zone_problems.insert(key, FAILED.into()).is_none() {
                inner.push(event(Action::Error, FAILED));
            }
        });
    }

    pub fn record_sync_outcome(&self, status: CheckStatus, error: Option<String>) {
        self.change(|inner| {
            inner.last_check_at = Some(iso(now_ms()));
            let ip = inner.current_ip.clone();
            inner.last_check_result = Some(CheckResult { status, ip, error });
        });
    }

    pub fn snapshot(&self) -> Snapshot {
        let inner = lock(&self.inner);
        let now = now_ms();
        let uptime = self.started.elapsed();
        let accounts = inner
            .layout
            .iter()
            .map(|(account, domains)| AccountInfo {
                id: account.clone(),
                domains: domains
                    .iter()
                    .map(|domain| DomainInfo {
                        name: domain.clone(),
                        records: inner
                            .records
                            .iter()
                            .filter(|record| record.account == *account && record.domain == *domain)
                            .cloned()
                            .collect(),
                    })
                    .collect(),
            })
            .collect();

        Snapshot {
            generated_at: iso(now),
            started_at: iso(now - uptime.as_millis() as i64),
            uptime_seconds: uptime.as_secs(),
            initial_ip: inner.initial_ip.clone(),
            current_ip: inner.current_ip.clone(),
            last_check_at: inner.last_check_at.clone(),
            last_check_result: inner.last_check_result.clone(),
            next_check_at: inner.next_check.map(|next| {
                let left = next.saturating_duration_since(Instant::now());
                iso(now + left.as_millis() as i64)
            }),
            scheduler: SchedulerInfo {
                enabled: self.scheduler_interval.is_some(),
                interval_seconds: self.interval_seconds,
            },
            ondemand: OndemandInfo { enabled: self.ondemand },
            ip_provider: inner.provider.clone(),
            counters: inner.counters.clone(),
            ui: UiInfo { refresh_seconds: self.refresh_seconds, history_size: self.history_size },
            accounts,
        }
    }

    /// Matching events, newest first.
    pub fn events(&self, filter: &EventFilter) -> Events {
        let inner = lock(&self.inner);
        let limit = filter.limit.unwrap_or(DEFAULT_EVENT_LIMIT).clamp(1, self.history_size);
        let matching = || inner.events.iter().rev().filter(|event| filter.matches(event));
        Events {
            events: matching().skip(filter.offset).take(limit).cloned().collect(),
            total: matching().count(),
        }
    }

    /// Matching events newer than `last_id`, newest first, and the id to continue from.
    pub fn events_since(&self, filter: &EventFilter, last_id: u64) -> (Vec<Event>, u64) {
        let inner = lock(&self.inner);
        let limit = filter.limit.unwrap_or(DEFAULT_EVENT_LIMIT).clamp(1, 1000);
        let events = inner
            .events
            .iter()
            .rev()
            .take_while(|event| event.id > last_id)
            .filter(|event| filter.matches(event))
            .take(limit)
            .cloned()
            .collect();
        (events, inner.next_event_id - 1)
    }
}

impl Record {
    fn new(account: &str, domain: &str, subdomain: &str) -> Self {
        Self {
            account: account.into(),
            domain: domain.into(),
            fqdn: if subdomain.is_empty() {
                domain.into()
            } else {
                format!("{subdomain}.{domain}")
            },
            kind: "A",
            subdomain: subdomain.into(),
            initial_value: None,
            current_value: None,
            status: RecordState::Pending,
            last_checked_at: None,
            last_changed_at: None,
            last_error: None,
            last_outcome: None,
        }
    }
}

fn join_unique<'a>(values: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut unique: Vec<&str> = Vec::new();
    for value in values {
        if !value.is_empty() && !unique.contains(&value) {
            unique.push(value);
        }
    }
    (!unique.is_empty()).then(|| unique.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ovh::RecordResult;
    use serde_json::{Value, json};
    use std::path::Path;

    fn store(history_size: usize) -> StateStore {
        let extra = json!({
            "security": {"apiKey": "0123456789abcdef0123456789abcdef"},
            "ui": {"historySize": history_size},
            "accounts": [{
                "id": "acc1",
                "credentials": {
                    "endpoint": "ovh-eu", "appKey": "a", "appSecret": "b", "consumerKey": "c",
                },
                "domains": [{"name": "example.com", "subdomains": ["@", "www"]}],
            }],
        });
        let config = crate::config::load_from(Path::new("/nonexistent"), Some(&extra.to_string()));
        StateStore::new(&config.unwrap())
    }

    fn result(
        sub: &str,
        status: SubdomainStatus,
        records: &[(Option<&str>, RecordStatus)],
    ) -> SubdomainResult {
        SubdomainResult {
            domain: "example.com".into(),
            subdomain: sub.into(),
            status,
            error: None,
            records: Some(
                records
                    .iter()
                    .map(|(previous, status)| RecordResult {
                        record_id: 1,
                        previous_target: previous.map(str::to_owned),
                        status: *status,
                        error: None,
                    })
                    .collect(),
            ),
        }
    }

    fn snapshot(store: &StateStore) -> Value {
        serde_json::to_value(store.snapshot()).unwrap()
    }

    fn record(store: &StateStore, index: usize) -> Value {
        snapshot(store)["accounts"][0]["domains"][0]["records"][index].clone()
    }

    fn messages(store: &StateStore) -> Vec<(Action, Option<String>)> {
        let mut events = store.events(&EventFilter::default()).events;
        events.reverse();
        events.into_iter().map(|event| (event.action, event.message)).collect()
    }

    const OK: RecordStatus = RecordStatus::Unchanged;
    const DONE: RecordStatus = RecordStatus::Updated;
    const BAD: RecordStatus = RecordStatus::Failed;

    #[test]
    fn starts_with_pending_records() {
        let store = store(10);
        assert_eq!(
            record(&store, 1),
            json!({
                "fqdn": "www.example.com", "type": "A", "subdomain": "www", "initialValue": null,
                "currentValue": null, "status": "pending", "lastCheckedAt": null,
                "lastChangedAt": null, "lastError": null,
            })
        );
        assert_eq!(record(&store, 0)["fqdn"], "example.com");
    }

    #[test]
    fn keeps_the_first_observed_value_as_initial() {
        let store = store(10);
        let updated = result("", SubdomainStatus::Updated, &[(Some("1.1.1.1"), DONE)]);
        store.record_subdomain(Trigger::Startup, "acc1", "2.2.2.2", &updated);
        let first = record(&store, 0);
        assert_eq!(
            (&first["initialValue"], &first["currentValue"]),
            (&json!("1.1.1.1"), &json!("2.2.2.2"))
        );
        assert_eq!(first["status"], "updated");
        assert!(first["lastChangedAt"].is_string());

        let same = result("", SubdomainStatus::Unchanged, &[(Some("2.2.2.2"), OK)]);
        store.record_subdomain(Trigger::Scheduler, "acc1", "2.2.2.2", &same);
        assert_eq!(record(&store, 0)["status"], "ok");
        assert_eq!(record(&store, 0)["initialValue"], "1.1.1.1");
        assert_eq!(
            messages(&store),
            [(Action::Updated, None)],
            "the check after an update is no news"
        );
    }

    #[test]
    fn partial_updates_show_every_value_in_use() {
        let store = store(10);
        let partial = result(
            "",
            SubdomainStatus::Partial,
            &[(Some("1.1.1.1"), DONE), (Some("3.3.3.3"), BAD)],
        );
        store.record_subdomain(Trigger::Startup, "acc1", "2.2.2.2", &partial);
        let record = record(&store, 0);
        assert_eq!(record["currentValue"], "2.2.2.2, 3.3.3.3");
        assert_eq!(record["status"], "error");
        assert!(record["lastChangedAt"].is_string());
        assert_eq!(snapshot(&store)["counters"], json!({"checks": 0, "updates": 1, "errors": 1}));
    }

    #[test]
    fn logs_an_error_once_and_its_recovery() {
        let store = store(10);
        let missing = result("", SubdomainStatus::NotFound, &[]);
        let fine = result("", SubdomainStatus::Unchanged, &[(Some("1.1.1.1"), OK)]);
        for outcome in [&missing, &missing, &fine, &fine] {
            store.record_subdomain(Trigger::Scheduler, "acc1", "1.1.1.1", outcome);
        }
        assert_eq!(
            messages(&store),
            [
                (Action::Error, Some("No se encontró el registro A en OVH".into())),
                (Action::Unchanged, Some("Recuperado tras un error".into())),
            ]
        );
        assert_eq!(snapshot(&store)["counters"]["errors"], 2);
    }

    #[test]
    fn tracks_the_public_ip() {
        let store = store(10);
        store.record_ip_check(Trigger::Startup, Ok("1.1.1.1"));
        store.record_ip_check(Trigger::Scheduler, Err("down"));
        store.record_ip_check(Trigger::Scheduler, Err("down"));
        assert_eq!(snapshot(&store)["currentIp"], "1.1.1.1");
        assert_eq!(
            snapshot(&store)["lastCheckResult"],
            json!({"status": "error", "ip": null, "error": "down"})
        );
        store.record_ip_check(Trigger::Scheduler, Ok("1.1.1.1"));
        store.record_ip_check(Trigger::Scheduler, Ok("2.2.2.2"));
        assert_eq!(snapshot(&store)["initialIp"], "1.1.1.1");
        assert_eq!(
            messages(&store),
            [
                (Action::Error, Some("down".into())),
                (Action::Unchanged, Some("IP pública disponible de nuevo".into())),
                (Action::PublicIpChanged, None),
            ]
        );
    }

    #[test]
    fn a_failed_refresh_marks_the_zone_but_keeps_the_root_cause() {
        let store = store(10);
        store.record_subdomain(
            Trigger::Startup,
            "acc1",
            "1.1.1.1",
            &result("", SubdomainStatus::Unchanged, &[(Some("1.1.1.1"), OK)]),
        );
        store.record_subdomain(
            Trigger::Startup,
            "acc1",
            "1.1.1.1",
            &result("www", SubdomainStatus::NotFound, &[]),
        );
        store.record_refresh(Trigger::Startup, "acc1", "example.com", false);
        store.record_refresh(Trigger::Scheduler, "acc1", "example.com", false);
        assert_eq!(record(&store, 0)["lastError"], "No se pudo refrescar la zona DNS en OVH");
        assert_eq!(record(&store, 1)["lastError"], "No se encontró el registro A en OVH");
        assert_eq!(messages(&store).len(), 3);
        store.record_refresh(Trigger::Scheduler, "acc1", "example.com", true);
        store.record_refresh(Trigger::Scheduler, "acc1", "example.com", true);
        assert_eq!(messages(&store).len(), 4);
    }

    #[test]
    fn an_account_error_marks_all_its_records_once() {
        let store = store(10);
        store.record_account_error(Trigger::Startup, "acc1", "boom");
        store.record_account_error(Trigger::Startup, "acc1", "boom");
        assert_eq!(record(&store, 0)["lastError"], "boom");
        assert_eq!(record(&store, 1)["status"], "error");
        assert_eq!(messages(&store).len(), 1);
    }

    #[test]
    fn bounds_and_filters_the_history() {
        let store = store(3);
        for index in 0..5 {
            store.record_ip_check(Trigger::Scheduler, Ok(&format!("1.1.1.{index}")));
        }
        let page = store.events(&EventFilter { limit: Some(1), offset: 1, ..Default::default() });
        assert_eq!(page.total, 3);
        assert_eq!(page.events[0].new_value.as_deref(), Some("1.1.1.3"));

        let none = EventFilter { action: Some(Action::Error), ..Default::default() };
        assert_eq!(store.events(&none).total, 0);

        let (newer, last) = store.events_since(&EventFilter::default(), 3);
        assert_eq!((newer.len(), newer[0].id, last), (1, 4, 4));
    }

    #[test]
    fn wakes_subscribers_up() {
        let store = store(3);
        let changes = store.subscribe();
        assert!(!changes.has_changed().unwrap());
        store.record_ip_check(Trigger::Startup, Ok("1.1.1.1"));
        assert!(changes.has_changed().unwrap());
    }
}
