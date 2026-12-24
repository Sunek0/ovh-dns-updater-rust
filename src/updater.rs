//! Sync orchestration: one run at a time, accounts in parallel.

use std::collections::BTreeMap;
use std::sync::Arc;

use rustls::crypto::aws_lc_rs::default_provider;
use serde::Serialize;
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};

use crate::config::Config;
use crate::ip::IpService;
use crate::log;
use crate::ovh::{AccountResult, AccountStatus, OvhAccount, RefreshStatus, SubdomainStatus};
use crate::state::{CheckStatus, StateStore, Trigger};

/// Outcome of a sync, ready to be sent to API clients.
#[derive(Debug, Serialize)]
pub struct SyncReport {
    pub ip: String,
    pub results: BTreeMap<String, &'static str>,
    pub details: BTreeMap<String, AccountResult>,
}

pub struct Updater {
    ip: IpService,
    accounts: Vec<OvhAccount>,
    store: Arc<StateStore>,
    queue: Arc<tokio::sync::Mutex<()>>,
}

impl Updater {
    pub fn new(config: &Config, store: Arc<StateStore>) -> Arc<Self> {
        let agent = new_agent();
        let accounts = config
            .accounts
            .iter()
            .filter(|account| account.enabled)
            .map(|account| OvhAccount::new(agent.clone(), account.clone()))
            .collect();
        Arc::new(Self {
            ip: IpService::new(agent, config.ip_providers.clone(), store.clone()),
            accounts,
            store,
            queue: Arc::default(),
        })
    }

    pub fn has_account(&self, id: &str) -> bool {
        self.accounts.iter().any(|account| account.id() == id)
    }

    pub async fn public_ip(self: &Arc<Self>) -> Result<String, String> {
        let this = self.clone();
        run_blocking(move || this.ip.public_ip(false).map(|ip| ip.to_string())).await
    }

    /// Syncs one account, or all of them. `ip` replaces detection.
    pub async fn sync(
        self: &Arc<Self>,
        account: Option<String>,
        ip: Option<String>,
        trigger: Trigger,
    ) -> Result<SyncReport, String> {
        // The guard moves into the task: if the HTTP client hangs up, the run goes on and the
        // next one still waits for it.
        let guard = self.queue.clone().lock_owned().await;
        let this = self.clone();
        run_blocking(move || {
            let _guard = guard;
            this.run(account.as_deref(), ip, trigger)
        })
        .await
    }

    fn run(
        &self,
        only: Option<&str>,
        ip: Option<String>,
        trigger: Trigger,
    ) -> Result<SyncReport, String> {
        // Whoever asks for a sync may do so because the address has just changed.
        let force = trigger == Trigger::Ondemand;
        let ip = match ip.map_or_else(|| self.ip.public_ip(force).map(|ip| ip.to_string()), Ok) {
            Ok(ip) => ip,
            Err(error) => {
                self.store.record_ip_check(trigger, Err(&error));
                return Err(error);
            }
        };
        self.store.record_ip_check(trigger, Ok(&ip));

        let accounts: Vec<_> = self
            .accounts
            .iter()
            .filter(|account| only.is_none_or(|only| account.id() == only))
            .collect();
        let results: Vec<_> = std::thread::scope(|scope| {
            let running: Vec<_> = accounts
                .iter()
                .map(|account| {
                    let ip = &ip;
                    scope.spawn(move || account.update(ip))
                })
                .collect();
            running.into_iter().map(|thread| thread.join().ok()).collect()
        });

        let mut report = SyncReport { ip, results: BTreeMap::new(), details: BTreeMap::new() };
        for (account, result) in accounts.iter().zip(results) {
            let result = result.unwrap_or_else(|| AccountResult {
                status: AccountStatus::Failed,
                error: Some("Account sync failed".into()),
                domains: Vec::new(),
            });
            self.record(account.id(), &result, &report.ip, trigger);
            let summary = match result.status {
                AccountStatus::Success => "Success",
                AccountStatus::Partial => "Partial",
                AccountStatus::Failed => "Failed",
            };
            log!(Info, "Account synced", account = account.id(), result = summary);
            report.results.insert(account.id().into(), summary);
            report.details.insert(account.id().into(), public_result(result));
        }

        let all = |status| report.details.values().all(|result| result.status == status);
        let status = if all(AccountStatus::Success) {
            CheckStatus::Ok
        } else if all(AccountStatus::Failed) {
            CheckStatus::Error
        } else {
            CheckStatus::Partial
        };
        let error = report.details.values().find_map(|result| result.error.clone());
        self.store.record_sync_outcome(status, error);
        Ok(report)
    }

    fn record(&self, account: &str, result: &AccountResult, ip: &str, trigger: Trigger) {
        for subdomain in result.domains.iter().flat_map(|domain| &domain.subdomains) {
            self.store.record_subdomain(trigger, account, ip, subdomain);
        }
        for domain in &result.domains {
            if domain.refresh != RefreshStatus::NotNeeded {
                let ok = domain.refresh == RefreshStatus::Ok;
                self.store.record_refresh(trigger, account, &domain.domain, ok);
            }
        }
        if let Some(error) = &result.error {
            self.store.record_account_error(trigger, account, error);
        }
    }
}

/// Replaces OVH's error texts with generic ones. The details stay in the log and in the UI.
fn public_result(mut result: AccountResult) -> AccountResult {
    for subdomain in result.domains.iter_mut().flat_map(|domain| &mut domain.subdomains) {
        subdomain.error = match subdomain.status {
            SubdomainStatus::Failed => Some("Update failed".into()),
            SubdomainStatus::Partial => Some("Partial update failed".into()),
            SubdomainStatus::NotFound => Some("Record not found".into()),
            SubdomainStatus::Updated | SubdomainStatus::Unchanged => None,
        };
        for record in subdomain.records.iter_mut().flatten() {
            record.error = record.error.take().map(|_| "Update failed".into());
        }
    }
    result
}

async fn run_blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(task).await.unwrap_or_else(|_| Err("internal error".into()))
}

fn new_agent() -> Agent {
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(Arc::new(default_provider()))
        .build();
    Agent::config_builder()
        .tls_config(tls)
        .user_agent(crate::USER_AGENT)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        // Syncs are minutes apart: idle connections would only hold memory.
        .max_idle_connections(2)
        .proxy(None)
        .build()
        .into()
}
