//! The DNS path, from the HTTP request to the calls OVH receives.

use crate::common::{Mock, Service, TOKEN, config};
use serde_json::{Value, json};

const APEX: (u64, &str, &str) = (1, "", "1.1.1.1");
const WWW: (u64, &str, &str) = (2, "www", "8.8.4.4");
const MAIL: (u64, &str, &str) = (3, "mail", "1.1.1.1");

fn subdomain(report: &Value, index: usize) -> &Value {
    &report["details"]["acc1"]["domains"][0]["subdomains"][index]
}

#[test]
fn updates_only_what_differs_and_refreshes_the_zone() {
    let mock = Mock::start(&[APEX, WWW, MAIL]);
    let service = Service::start(config(&mock, |_| {}));

    let reply = service.admin("POST", "/api/sync");
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.json(),
        json!({
            "ip": "8.8.4.4",
            "results": {"acc1": "Success"},
            "details": {"acc1": {"status": "success", "domains": [{
                "domain": "example.com",
                "refresh": "ok",
                "subdomains": [
                    {"domain": "example.com", "subdomain": "", "status": "updated", "records": [
                        {"recordId": 1, "previousTarget": "1.1.1.1", "status": "updated"}]},
                    {"domain": "example.com", "subdomain": "www", "status": "unchanged", "records": [
                        {"recordId": 2, "previousTarget": "8.8.4.4", "status": "unchanged"}]},
                ],
            }]}},
        })
    );
    assert_eq!(
        mock.calls(),
        [
            "GET /domain/zone/example.com/record?fieldType=A&subDomain=",
            "GET /domain/zone/example.com/record/1",
            r#"PUT /domain/zone/example.com/record/1 {"target":"8.8.4.4"}"#,
            "GET /domain/zone/example.com/record?fieldType=A&subDomain=www",
            "GET /domain/zone/example.com/record/2",
            "POST /domain/zone/example.com/refresh",
        ]
    );
    assert_eq!(mock.state.lock().unwrap().records[2].2, "1.1.1.1", "mail is not managed");

    // Nothing to change, but the zone is refreshed all the same.
    service.admin("POST", "/api/sync");
    let calls = mock.calls();
    assert!(!calls.iter().any(|call| call.starts_with("PUT")));
    assert!(calls.last().unwrap().starts_with("POST"));
}

#[test]
fn never_touches_records_of_another_name() {
    let mock = Mock::start(&[APEX, WWW, MAIL]);
    // OVH ignores the filter and lists the whole zone.
    mock.state.lock().unwrap().ignore_filter = true;
    let service = Service::start(config(&mock, |raw| {
        raw["accounts"][0]["domains"][0]["subdomains"] = json!(["@", "vpn"]);
    }));
    let report = service.admin("POST", "/api/sync").json();
    assert_eq!(subdomain(&report, 0)["status"], "updated");
    assert_eq!(subdomain(&report, 1)["status"], "not-found");
    let state = mock.state.lock().unwrap();
    let targets: Vec<_> = state.records.iter().map(|record| record.2.as_str()).collect();
    assert_eq!(targets, ["8.8.4.4", "8.8.4.4", "1.1.1.1"], "only the apex changes");
}

#[test]
fn applies_the_record_strategy() {
    let records = [(1, "", "1.1.1.1"), (2, "", "2.2.2.2")];
    for (strategy, status, targets) in [
        ("all", "updated", ["8.8.4.4", "8.8.4.4"]),
        ("single", "updated", ["8.8.4.4", "2.2.2.2"]),
        ("fail", "failed", ["1.1.1.1", "2.2.2.2"]),
    ] {
        let mock = Mock::start(&records);
        let service = Service::start(config(&mock, |raw| {
            raw["accounts"][0]["recordStrategy"] = json!(strategy);
            raw["accounts"][0]["domains"][0]["subdomains"] = json!(["@"]);
        }));
        let report = service.admin("POST", "/api/sync").json();
        assert_eq!(subdomain(&report, 0)["status"], status, "{strategy}");
        let state = mock.state.lock().unwrap();
        assert_eq!([&state.records[0].2, &state.records[1].2], targets, "{strategy}");
    }
}

#[test]
fn reports_partial_failures_without_leaking_details() {
    let mock = Mock::start(&[APEX, WWW]);
    let service = Service::start(config(&mock, |_| {}));
    mock.state.lock().unwrap().broken.push((
        "PUT /domain/zone/example.com/record/1",
        403,
        "key APPKEY_VALUE not allowed",
    ));

    let reply = service.admin("POST", "/api/sync");
    let report = reply.json();
    assert_eq!(report["results"]["acc1"], "Partial");
    assert_eq!(
        subdomain(&report, 0),
        &json!({
            "domain": "example.com", "subdomain": "", "status": "failed", "error": "Update failed",
            "records": [{"recordId": 1, "previousTarget": "1.1.1.1", "status": "failed", "error": "Update failed"}],
        })
    );

    mock.state.lock().unwrap().broken = vec![("GET /domain", 403, "key APPKEY_VALUE not allowed")];
    service.admin("POST", "/api/sync");
    let status = service.admin("GET", "/api/status");
    let record = &status.json()["accounts"][0]["domains"][0]["records"][0];
    assert_eq!(
        record["lastError"],
        "OVH API Error [GET /domain/zone/example.com/record]: key [redacted] not allowed (HTTP 403)"
    );
    for secret in [
        "APPKEY_VALUE",
        "APPSECRET_VALUE",
        "CONSUMER_VALUE",
        "PROVIDER_SECRET",
        crate::common::KEY,
        TOKEN,
    ] {
        assert!(!status.text.contains(secret), "{secret}");
    }
}

#[test]
fn missing_records_and_failed_refreshes_are_failures() {
    let mock = Mock::start(&[APEX]);
    let service = Service::start(config(&mock, |_| {}));
    let report = service.admin("POST", "/api/sync").json();
    assert_eq!(report["results"]["acc1"], "Partial");
    assert_eq!(subdomain(&report, 1)["status"], "not-found");

    let mock = Mock::start(&[APEX, WWW]);
    mock.state.lock().unwrap().broken.push(("POST", 500, "later"));
    let service = Service::start(config(&mock, |_| {}));
    let report = service.admin("POST", "/api/sync").json();
    assert_eq!(report["results"]["acc1"], "Partial");
    assert_eq!(report["details"]["acc1"]["domains"][0]["refresh"], "failed");
}

#[test]
fn a_stalled_answer_does_not_block_the_updater() {
    let mock = Mock::start(&[APEX, WWW]);
    mock.state.lock().unwrap().stalled.push("GET /domain/zone/example.com/record/1");
    let service = Service::start(config(&mock, |_| {}));
    let started = std::time::Instant::now();
    let report = service.admin("POST", "/api/sync").json();
    assert!(started.elapsed().as_secs() < 5);
    assert_eq!(subdomain(&report, 0)["status"], "failed");
    assert_eq!(subdomain(&report, 1)["status"], "unchanged");
}

#[test]
fn refuses_addresses_that_are_not_public_ipv4() {
    let mock = Mock::start(&[APEX, WWW]);
    let service = Service::start(config(&mock, |_| {}));
    let long = "8".repeat(65);
    for (status, body, error) in [
        (200, "192.168.1.1", "Response is not a public IPv4 address"),
        (200, "2001:4860:4860::8888", "Response is not a public IPv4 address"),
        (200, "<html>", "Response is not a public IPv4 address"),
        (200, long.as_str(), "Response larger than 64 bytes"),
        (302, "8.8.4.4", "Status 302"),
        (500, "8.8.4.4", "Status 500"),
    ] {
        let mut state = mock.state.lock().unwrap();
        (state.ip_status, state.ip) = (status, body.into());
        drop(state);
        let reply = service.admin("POST", "/api/sync");
        assert_eq!((reply.status, reply.json()), (502, json!({"error": "Sync failed"})));
        let provider = service.admin("GET", "/api/status").json()["ipProvider"].clone();
        assert_eq!(
            provider["failures"],
            json!([{"provider": format!("{}/ip", mock.url), "error": error}])
        );
    }
    assert!(mock.calls().is_empty(), "OVH must not be called");
}

#[test]
fn falls_back_to_the_next_provider() {
    let mock = Mock::start(&[APEX, WWW]);
    let good = mock.url.clone();
    let service = Service::start(config(&mock, |raw| {
        raw["ipProviders"] = json!(["http://127.0.0.1:1/ip", format!("{good}/ip")]);
    }));
    for _ in 0..5 {
        assert_eq!(service.admin("POST", "/api/sync").status, 200);
    }
}

#[test]
fn syncs_on_demand_never_use_a_cached_address() {
    let mock = Mock::start(&[APEX, WWW]);
    let service = Service::start(config(&mock, |_| {}));
    let ip_calls = || mock.state.lock().unwrap().ip_calls;
    assert_eq!(service.call("GET", "/api/public-ip", &[]).json(), json!({"ip": "8.8.4.4"}));
    service.call("GET", "/api/public-ip", &[]);
    assert_eq!(ip_calls(), 1);

    // A router calls `checkip` right after its address changes.
    let checkip = format!("/api/{TOKEN}/checkip");
    for (ip, method, path) in [
        ("9.9.9.1", "GET", checkip.as_str()),
        ("9.9.9.2", "POST", "/api/accounts/acc1/sync"),
        ("9.9.9.3", "POST", "/api/sync"),
    ] {
        mock.state.lock().unwrap().ip = ip.into();
        assert_eq!(service.admin(method, path).json()["ip"], ip, "{path}");
    }
}

#[test]
fn follows_the_ovh_clock_when_the_local_one_drifts() {
    let mock = Mock::start(&[APEX, WWW]);
    let service = Service::start(config(&mock, |_| {}));
    for shift in [0, 120, -120] {
        mock.state.lock().unwrap().clock_shift = shift;
        let report = service.admin("POST", "/api/sync").json();
        assert_eq!(report["results"]["acc1"], "Success", "{shift}");
    }
}

#[test]
fn the_scheduler_syncs_at_startup_and_retries_soon_without_an_address() {
    let mock = Mock::start(&[APEX, WWW]);
    mock.state.lock().unwrap().ip_status = 500;
    let mut config = config(&mock, |raw| raw["scheduler"] = json!({"enabled": true}));
    // Retries never wait longer than the interval; this keeps the test short.
    config.interval = std::time::Duration::from_secs(1);
    let service = Service::start(config);

    let wait_for = |check: &dyn Fn(&Value) -> bool| {
        for _ in 0..50 {
            let status = service.admin("GET", "/api/status").json();
            if check(&status) {
                return status;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("timed out");
    };
    wait_for(&|status| status["lastCheckResult"]["status"] == "error");
    mock.state.lock().unwrap().ip_status = 200;
    let status = wait_for(&|status| {
        status["accounts"][0]["domains"][0]["records"][0]["currentValue"] == "8.8.4.4"
    });
    assert_eq!(status["scheduler"], json!({"enabled": true, "intervalSeconds": 1}));
    assert!(status["nextCheckAt"].is_string());
}
