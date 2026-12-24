//! Routes, authentication, limits and the event stream.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use crate::common::{HEADER_TIMEOUT, KEY, Mock, Service, TOKEN, config};
use serde_json::{Value, json};

const RECORDS: [(u64, &str, &str); 2] = [(1, "", "1.1.1.1"), (2, "www", "8.8.4.4")];

fn two_accounts(raw: &mut Value) {
    let mut second = raw["accounts"][0].clone();
    second["id"] = json!("acc2");
    second["token"] = json!("another-token-0123456789-another");
    raw["accounts"].as_array_mut().unwrap().push(second);
}

#[test]
fn serves_the_ui_and_health_without_a_key() {
    let mock = Mock::start(&RECORDS);
    let service = Service::start(config(&mock, |_| {}));
    assert_eq!(service.call("GET", "/health", &[]).json(), json!({"status": "ok"}));
    for (path, kind) in [
        ("/", "text/html; charset=utf-8"),
        ("/app.js", "text/javascript; charset=utf-8"),
        ("/theme.js", "text/javascript; charset=utf-8"),
        ("/styles.css", "text/css; charset=utf-8"),
    ] {
        let reply = service.call("GET", path, &[]);
        assert_eq!((reply.status, reply.header("content-type")), (200, kind));
        assert!(reply.header("content-security-policy").contains("frame-ancestors 'none'"));
        assert_eq!(reply.header("x-frame-options"), "DENY");
    }
    let missing = service.call("GET", "/nope", &[]);
    assert_eq!((missing.status, missing.json()), (404, json!({"error": "Not found"})));
}

#[test]
fn management_routes_need_the_master_key() {
    let mock = Mock::start(&RECORDS);
    let service = Service::start(config(&mock, |_| {}));
    let account = format!("Bearer {TOKEN}");
    for (method, path) in [
        ("GET", "/api/status"),
        ("GET", "/api/events"),
        ("GET", "/api/stream"),
        ("POST", "/api/sync"),
        ("POST", "/api/accounts/acc1/sync"),
    ] {
        let headers = [("authorization", account.as_str()), ("x-forwarded-for", "9.9.9.9")];
        let reply = service.call(method, path, &headers);
        assert_eq!((reply.status, reply.json()), (401, json!({"error": "Unauthorized"})), "{path}");
        assert_eq!(reply.header("cache-control"), "no-store");
        assert_eq!(reply.header("x-content-type-options"), "nosniff");
    }
    assert!(mock.calls().is_empty());
}

#[test]
fn path_tokens_reach_only_their_account() {
    let mock = Mock::start(&RECORDS);
    let service = Service::start(config(&mock, two_accounts));
    let accounts = |path: String| {
        let report = service.call("GET", &path, &[]).json();
        report["results"].as_object().unwrap().keys().cloned().collect::<Vec<_>>()
    };
    assert_eq!(accounts(format!("/api/{TOKEN}/checkip")), ["acc1"]);
    assert_eq!(accounts(format!("/api/{KEY}/checkip")), ["acc1", "acc2"]);
    assert_eq!(accounts(format!("/api/{TOKEN}/setip/9.9.9.9")), ["acc1"]);
    assert_eq!(mock.state.lock().unwrap().records[0].2, "9.9.9.9");

    let bad = service.call("GET", &format!("/api/{TOKEN}/setip/999.1.1.1"), &[]);
    assert_eq!((bad.status, bad.json()), (400, json!({"error": "Invalid IPv4 address"})));

    let private = service.call("GET", &format!("/api/{TOKEN}/setip/192.168.1.10"), &[]);
    assert_eq!(
        (private.status, private.json()),
        (400, json!({"error": "Not a public IPv4 address"}))
    );
    assert_eq!(mock.state.lock().unwrap().records[0].2, "9.9.9.9");

    let legacy = Service::start(config(&mock, |raw| {
        two_accounts(raw);
        raw["security"]["allowLegacyGlobalAccountTokens"] = json!(true);
    }));
    let report = legacy.call("GET", &format!("/api/{TOKEN}/checkip"), &[]).json();
    assert_eq!(report["results"].as_object().unwrap().len(), 2);
}

#[test]
fn disabled_accounts_neither_sync_nor_authenticate() {
    let mock = Mock::start(&RECORDS);
    let service = Service::start(config(&mock, |raw| raw["accounts"][0]["enabled"] = json!(false)));
    assert_eq!(service.call("GET", &format!("/api/{TOKEN}/checkip"), &[]).status, 401);
    assert_eq!(service.admin("POST", "/api/accounts/acc1/sync").status, 404);
    assert_eq!(service.admin("GET", "/api/status").json()["accounts"], json!([]));
}

#[test]
fn head_requests_do_not_sync() {
    let mock = Mock::start(&RECORDS);
    let service = Service::start(config(&mock, |_| {}));
    assert_eq!(service.call("HEAD", &format!("/api/{KEY}/checkip"), &[]).status, 404);
    assert!(mock.calls().is_empty());
}

#[test]
fn syncs_a_single_account() {
    let mock = Mock::start(&RECORDS);
    let service = Service::start(config(&mock, two_accounts));
    let report = service.admin("POST", "/api/accounts/acc2/sync").json();
    assert_eq!(
        (&report["message"], &report["results"]),
        (&json!("Synced"), &json!({"acc2": "Success"}))
    );
}

#[test]
fn limits_requests_and_failed_logins() {
    let mock = Mock::start(&RECORDS);
    let service = Service::start(config(&mock, |_| {}));
    let codes = |count, call: &dyn Fn() -> u16| (0..count).map(|_| call()).collect::<Vec<_>>();

    let ip = codes(11, &|| service.call("GET", "/api/public-ip", &[]).status);
    assert_eq!((&ip[..10], ip[10]), (&[200; 10][..], 429));

    // Without `trustProxy`, a forged header does not give a fresh allowance.
    let failed =
        codes(11, &|| service.call("GET", "/api/status", &[("x-forwarded-for", "5.5.5.5")]).status);
    assert_eq!((&failed[..10], failed[10]), (&[401; 10][..], 429));
    let blocked = service.admin("GET", "/api/status");
    assert_eq!((blocked.status, blocked.json()), (429, json!({"error": "Too many requests"})));
    assert!(blocked.header("retry-after").parse::<u64>().unwrap() <= 60);

    let proxied = Service::start(config(&mock, |raw| raw["server"] = json!({"trustProxy": true})));
    let from =
        |client: &str| proxied.call("GET", "/api/status", &[("x-forwarded-for", client)]).status;
    // Only the last address comes from the proxy; the client makes up the others.
    for forged in 0..10 {
        from(&format!("5.5.5.{forged}, 6.6.6.6"));
    }
    assert_eq!((from("6.6.6.6"), from("5.5.5.5"), from("6.6.6.6, 7.7.7.7")), (429, 401, 401));
}

#[test]
fn closes_silent_connections_but_not_open_streams() {
    let mock = Mock::start(&RECORDS);
    let service = Service::start(config(&mock, |_| {}));
    let connect = |request: &str| {
        let mut socket = TcpStream::connect(service.url.strip_prefix("http://").unwrap()).unwrap();
        socket.set_read_timeout(Some(HEADER_TIMEOUT * 4)).unwrap();
        socket.write_all(request.as_bytes()).unwrap();
        socket
    };
    let mut stream = connect(&format!(
        "GET /api/stream HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {KEY}\r\n\r\n"
    ));
    // Nothing sent, half a request, and a finished request on a connection kept alive.
    for request in ["", "GET /hea", "GET /health HTTP/1.1\r\nHost: x\r\n\r\n"] {
        // Reading to the end fails with a timeout unless the server closes the connection.
        connect(request).read_to_end(&mut Vec::new()).expect(request);
    }

    let mut lines = BufReader::new(&mut stream).lines().map(Result::unwrap);
    lines.by_ref().find(|line| line == "event: bootstrap").unwrap();
    service.admin("POST", "/api/sync");
    lines.by_ref().find(|line| line == "event: update").unwrap();
}

#[test]
fn filters_events_and_validates_the_query() {
    let mock = Mock::start(&RECORDS);
    let service = Service::start(config(&mock, |_| {}));
    service.admin("POST", "/api/sync");
    let all = service.admin("GET", "/api/events").json();
    assert_eq!(all["total"], 2);
    assert_eq!(all["events"][0]["fqdn"], "www.example.com", "newest first");
    let updated =
        service.admin("GET", "/api/events?type=updated&account=acc1&domain=&limit=5").json();
    assert_eq!(updated["total"], 1);
    assert_eq!(updated["events"][0]["oldValue"], "1.1.1.1");
    for (query, error) in [
        ("limit=0", "Invalid limit"),
        ("limit=x", "Invalid limit"),
        ("offset=-1", "Invalid offset"),
        ("type=other", "Invalid event type"),
    ] {
        for route in ["events", "stream"] {
            let reply = service.admin("GET", &format!("/api/{route}?{query}"));
            assert_eq!((reply.status, reply.json()), (400, json!({"error": error})));
        }
    }
}

#[test]
fn features_can_be_turned_off() {
    let mock = Mock::start(&RECORDS);
    let no_ui = Service::start(config(&mock, |raw| raw["ui"] = json!({"enabled": false})));
    assert_eq!(no_ui.call("GET", "/", &[]).status, 404);
    assert_eq!(no_ui.admin("GET", "/api/status").status, 404);
    assert_eq!(no_ui.admin("POST", "/api/sync").status, 200);

    let no_api = Service::start(config(&mock, |raw| raw["ondemand"] = json!({"enabled": false})));
    assert_eq!(no_api.admin("POST", "/api/sync").status, 404);
    assert_eq!(no_api.call("GET", &format!("/api/{KEY}/checkip"), &[]).status, 404);
    assert_eq!(no_api.admin("GET", "/api/status").json()["ondemand"], json!({"enabled": false}));
}

#[test]
fn streams_a_bootstrap_then_updates_and_closes_on_shutdown() {
    let mock = Mock::start(&RECORDS);
    let mut service = Service::start(config(&mock, |_| {}));

    let address = service.url.strip_prefix("http://").unwrap();
    let mut socket = TcpStream::connect(address).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        socket,
        "GET /api/stream?type=updated HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {KEY}\r\n\r\n"
    )
    .unwrap();
    let mut lines = BufReader::new(socket).lines().map_while(Result::ok);
    let mut next = |name: &str| -> Value {
        lines.by_ref().find(|line| line == &format!("event: {name}")).expect(name);
        serde_json::from_str(lines.next().unwrap().strip_prefix("data: ").unwrap()).unwrap()
    };

    let bootstrap = next("bootstrap");
    assert_eq!((&bootstrap["events"], &bootstrap["total"]), (&json!([]), &json!(0)));
    assert_eq!(bootstrap["snapshot"]["currentIp"], json!(null));

    service.admin("POST", "/api/sync");
    // The sync may span several updates; the event comes in exactly one of them.
    let events: Vec<Value> = std::iter::repeat_with(|| next("update"))
        .find_map(|update| Some(update["events"].as_array()?.clone()).filter(|e| !e.is_empty()))
        .unwrap();
    assert_eq!((events.len(), &events[0]["action"]), (1, &json!("updated")));

    let started = Instant::now();
    service.stop.send(true).unwrap();
    service.thread.take().unwrap().join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2), "an open stream must not delay shutdown");
}
