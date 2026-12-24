//! A fake OVH API plus IP provider, and a running service pointed at it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ovh_dns_updater::config::{self, Config};
use ovh_dns_updater::state::StateStore;
use ovh_dns_updater::updater::Updater;
use ovh_dns_updater::{http, scheduler};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::sync::watch;

pub const KEY: &str = "0123456789abcdef0123456789abcdef";
pub const TOKEN: &str = "fedcba9876543210fedcba9876543210";
/// Far from the local clock, so signatures only work if OVH's time is used.
const OVH_TIME: i64 = 1_000_000_000;
/// Short, so that tests can wait for it.
pub const HEADER_TIMEOUT: Duration = Duration::from_millis(500);

pub struct Mock {
    pub url: String,
    pub state: Mutex<MockState>,
}

#[derive(Default)]
pub struct MockState {
    /// Raw HTTP answer body of the IP provider.
    pub ip: String,
    pub ip_status: u16,
    /// (id, subDomain, target)
    pub records: Vec<(u64, &'static str, String)>,
    /// `METHOD path` prefixes that answer an error, with its status and message.
    pub broken: Vec<(&'static str, u16, &'static str)>,
    /// `METHOD path` prefixes that never answer.
    pub stalled: Vec<&'static str>,
    /// Answers record searches with every record of the zone.
    pub ignore_filter: bool,
    /// Every signed call, as `METHOD path body`.
    pub calls: Vec<String>,
    pub ip_calls: usize,
    /// Seconds that OVH's clock has moved away from the local one.
    pub clock_shift: i64,
}

impl Mock {
    pub fn start(records: &[(u64, &'static str, &str)]) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mock = Arc::new(Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            state: Mutex::new(MockState {
                ip: "8.8.4.4\n".into(),
                ip_status: 200,
                records: records.iter().map(|(id, sub, ip)| (*id, *sub, ip.to_string())).collect(),
                ..Default::default()
            }),
        });
        let server = mock.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let server = server.clone();
                std::thread::spawn(move || server.answer(stream.unwrap()));
            }
        });
        mock
    }

    pub fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().calls)
    }

    fn answer(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut parts = line.split(' ');
        let (method, path) = (parts.next().unwrap().to_owned(), parts.next().unwrap().to_owned());
        let mut headers = std::collections::HashMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let Some((name, value)) = line.trim().split_once(": ") else { break };
            headers.insert(name.to_lowercase(), value.to_owned());
        }
        if method == "POST" || method == "PUT" {
            assert!(
                headers.contains_key("content-length"),
                "{method} without a length: {headers:?}"
            );
        }
        let length = headers.get("content-length").map_or(0, |value| value.parse().unwrap());
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let body = String::from_utf8(body).unwrap();

        let call = format!("{method} {path}");
        let stalled =
            |state: &MockState| state.stalled.iter().any(|prefix| call.starts_with(prefix));
        if stalled(&self.state.lock().unwrap()) {
            std::thread::sleep(Duration::from_secs(20));
            return;
        }

        let (status, answer) = self.route(&method, &path, &headers, &body);
        let extra =
            if status == 302 { format!("Location: {}/other\r\n", self.url) } else { String::new() };
        let _ = write!(
            reader.get_mut(),
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{answer}",
            answer.len()
        );
    }

    fn route(
        &self,
        method: &str,
        path: &str,
        headers: &std::collections::HashMap<String, String>,
        body: &str,
    ) -> (u16, String) {
        let mut state = self.state.lock().unwrap();
        if path.starts_with("/ip") {
            state.ip_calls += 1;
            return (state.ip_status, state.ip.clone());
        }
        let fail = |status, message: &str| (status, json!({ "message": message }).to_string());
        if headers["x-ovh-application"] != "APPKEY_VALUE" {
            return fail(403, "bad application key");
        }
        if path == "/auth/time" {
            return (200, (OVH_TIME + state.clock_shift).to_string());
        }

        let time = &headers["x-ovh-timestamp"];
        let signed =
            format!("APPSECRET_VALUE+CONSUMER_VALUE+{method}+{}{path}+{body}+{time}", self.url);
        let digest: String =
            Sha1::digest(signed).iter().map(|byte| format!("{byte:02x}")).collect();
        let drift = time.parse::<i64>().unwrap() - OVH_TIME - state.clock_shift;
        if headers["x-ovh-signature"] != format!("$1${digest}")
            || headers["x-ovh-consumer"] != "CONSUMER_VALUE"
            || !(0..30).contains(&drift)
        {
            return fail(403, "bad signature");
        }

        let call = format!("{method} {path}");
        state.calls.push(format!("{call} {body}").trim_end().to_owned());
        if let Some((_, status, message)) =
            state.broken.iter().find(|(prefix, ..)| call.starts_with(prefix))
        {
            return fail(*status, message);
        }

        const ZONE: &str = "/domain/zone/example.com";
        let rest = path.strip_prefix(ZONE).expect("only the test zone is used");
        if rest == "/refresh" {
            return (200, "null".into());
        }
        if let Some(sub) = rest.strip_prefix("/record?fieldType=A&subDomain=") {
            let ids: Vec<_> = state
                .records
                .iter()
                .filter(|record| state.ignore_filter || record.1 == sub)
                .map(|record| record.0)
                .collect();
            return (200, json!(ids).to_string());
        }
        let id: u64 = rest.strip_prefix("/record/").unwrap().parse().unwrap();
        let record = state.records.iter_mut().find(|record| record.0 == id).unwrap();
        if method == "PUT" {
            let body: Value = serde_json::from_str(body).unwrap();
            record.2 = body["target"].as_str().unwrap().to_owned();
            return (200, "null".into());
        }
        (
            200,
            json!({"id": id, "subDomain": record.1, "target": record.2, "fieldType": "A"})
                .to_string(),
        )
    }
}

pub struct Service {
    pub url: String,
    pub stop: watch::Sender<bool>,
    pub thread: Option<std::thread::JoinHandle<()>>,
}

/// Configuration with one account on the mock; `adjust` edits the raw values first.
pub fn config(mock: &Mock, adjust: impl FnOnce(&mut Value)) -> Config {
    let mut raw = json!({
        "security": {"apiKey": KEY, "allowInsecureIpProviders": true},
        "scheduler": {"enabled": false},
        "ipProviders": [format!("{}/ip?key=PROVIDER_SECRET", mock.url)],
        "accounts": [{
            "id": "acc1",
            "token": TOKEN,
            "credentials": {
                "endpoint": "ovh-eu", "appKey": "APPKEY_VALUE", "appSecret": "APPSECRET_VALUE",
                "consumerKey": "CONSUMER_VALUE", "timeout": 1500,
            },
            "domains": [{"name": "example.com", "subdomains": ["@", "www"]}],
        }],
    });
    adjust(&mut raw);
    let mut config =
        config::load_from(std::path::Path::new("/nonexistent"), Some(&raw.to_string())).unwrap();
    for account in &mut config.accounts {
        account.credentials.api_url = mock.url.clone();
    }
    config
}

impl Service {
    pub fn start(config: Config) -> Self {
        let (stop, stopped) = watch::channel(false);
        let (send_url, url) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                let config = Arc::new(config);
                let store = Arc::new(StateStore::new(&config));
                let updater = Updater::new(&config, store.clone());
                let router =
                    http::router(config.clone(), updater.clone(), store.clone(), stopped.clone());
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                send_url.send(format!("http://{}", listener.local_addr().unwrap())).unwrap();
                if config.scheduler {
                    tokio::spawn(scheduler::run(updater, store, config.interval, stopped.clone()));
                }
                http::serve(listener, router, HEADER_TIMEOUT, stopped).await;
            });
        });
        Self { url: url.recv().unwrap(), stop, thread: Some(thread) }
    }

    pub fn call(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .into();
        let mut request =
            axum::http::Request::builder().method(method).uri(format!("{}{path}", self.url));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = agent.run(request.body(()).unwrap()).unwrap();
        Reply {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            text: response.body_mut().read_to_string().unwrap(),
        }
    }

    /// A request with the master key.
    pub fn admin(&self, method: &str, path: &str) -> Reply {
        self.call(method, path, &[("authorization", &format!("Bearer {KEY}"))])
    }
}

pub struct Reply {
    pub status: u16,
    pub headers: axum::http::HeaderMap,
    pub text: String,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap()
    }

    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |value| value.to_str().unwrap())
    }
}
