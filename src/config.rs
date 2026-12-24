//! Configuration: embedded defaults, then `local.yml`, then the `CONFIG_JSON` variable.
//!
//! The file format is the one of ovh-dns-updater-ng. Validation reports every problem at once
//! and never echoes a configured value, since most of them are secrets.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::http::Uri;
use serde_json::{Map, Value};
use yaml_rust2::{Yaml, YamlLoader};

use crate::log::Level;

const DEFAULTS: &str = include_str!("../config/default.yaml");
const LOCAL_FILES: [&str; 2] = ["local.yml", "local.yaml"];

const MIN_SECRET_LENGTH: usize = 32;
const MIN_SECRET_DIVERSITY: usize = 8;
const PLACEHOLDERS: [&str; 5] = [
    "changeme",
    "cambiarporunaclavelargayaleatoria",
    "mysecretpathtoken",
    "yourapikey",
    "yoursecret",
];

pub const ENDPOINTS: [(&str, &str); 11] = [
    ("ovh-eu", "https://eu.api.ovh.com/1.0"),
    ("ovh-us", "https://api.us.ovhcloud.com/1.0"),
    ("ovh-ca", "https://ca.api.ovh.com/1.0"),
    ("sys-eu", "https://eu.api.soyoustart.com/1.0"),
    ("sys-ca", "https://ca.api.soyoustart.com/1.0"),
    ("soyoustart-eu", "https://eu.api.soyoustart.com/1.0"),
    ("soyoustart-ca", "https://ca.api.soyoustart.com/1.0"),
    ("ks-eu", "https://eu.api.kimsufi.com/1.0"),
    ("ks-ca", "https://ca.api.kimsufi.com/1.0"),
    ("kimsufi-eu", "https://eu.api.kimsufi.com/1.0"),
    ("kimsufi-ca", "https://ca.api.kimsufi.com/1.0"),
];

pub struct Config {
    pub port: u16,
    pub host: String,
    pub log_level: Level,
    pub trust_proxy: bool,
    pub api_key: String,
    pub allow_legacy_global_account_tokens: bool,
    pub ondemand: bool,
    pub scheduler: bool,
    pub interval: Duration,
    pub ui: bool,
    pub history_size: usize,
    pub refresh_seconds: u64,
    pub ip_providers: Vec<String>,
    pub accounts: Vec<Account>,
}

#[derive(Clone)]
pub struct Account {
    pub id: String,
    pub enabled: bool,
    pub token: Option<String>,
    pub strategy: Strategy,
    pub credentials: Credentials,
    pub domains: Vec<Domain>,
}

#[derive(Clone)]
pub struct Credentials {
    /// Base URL of the OVH API.
    pub api_url: String,
    pub app_key: String,
    pub app_secret: String,
    pub consumer_key: String,
    pub timeout: Duration,
}

#[derive(Clone)]
pub struct Domain {
    pub name: String,
    /// Names as OVH expects them: the root record is the empty string.
    pub subdomains: Vec<String>,
}

/// What to do when a subdomain has several `A` records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    All,
    Single,
    Fail,
}

/// Loads the configuration of this process from its environment.
pub fn load() -> Result<Config, String> {
    let dir =
        std::env::var_os("CONFIG_DIR").map_or_else(|| PathBuf::from("/config"), PathBuf::from);
    let json = std::env::var("CONFIG_JSON").ok().filter(|json| !json.is_empty());
    load_from(&dir, json.as_deref())
}

pub fn load_from(dir: &Path, json: Option<&str>) -> Result<Config, String> {
    let mut raw = parse_yaml(DEFAULTS).expect("embedded defaults are valid");

    let mut found = Vec::new();
    for name in LOCAL_FILES {
        let path = dir.join(name);
        match std::fs::read_to_string(&path) {
            Ok(text) => found.push((path, text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("Cannot read {}: {err}", path.display())),
        }
    }
    if found.len() > 1 {
        return Err(format!("Both local.yml and local.yaml exist in {}; keep one", dir.display()));
    }
    let has_file = !found.is_empty();
    for (path, text) in found {
        let local =
            parse_yaml(&text).map_err(|at| format!("Cannot parse {}: {at}", path.display()))?;
        merge(&mut raw, local);
    }

    if let Some(json) = json {
        // serde_json errors only carry a position and the kind of problem.
        let extra: Value = serde_json::from_str(json).map_err(|err| {
            format!("Cannot parse CONFIG_JSON: line {} column {}", err.line(), err.column())
        })?;
        merge(&mut raw, extra);
    }

    validate(&raw).map_err(|issues| {
        let hint = if has_file || json.is_some() {
            String::new()
        } else {
            format!(" (there is no local.yml in {})", dir.display())
        };
        format!("Invalid configuration: {}{hint}", issues.join("; "))
    })
}

/// Parses YAML into JSON values. The error is only a position: the parser's own message can quote
/// the file.
fn parse_yaml(text: &str) -> Result<Value, String> {
    let docs = YamlLoader::load_from_str(text).map_err(|err| {
        let at = err.marker();
        format!("invalid YAML near line {} column {}", at.line(), at.col() + 1)
    })?;
    match docs.as_slice() {
        [] => Ok(Value::Null),
        [doc] => to_json(doc),
        _ => Err("it contains several YAML documents".into()),
    }
}

fn to_json(yaml: &Yaml) -> Result<Value, String> {
    Ok(match yaml {
        Yaml::Real(text) => text.parse::<f64>().map_or(Value::Null, Value::from),
        Yaml::Integer(number) => (*number).into(),
        Yaml::String(text) => text.as_str().into(),
        Yaml::Boolean(flag) => (*flag).into(),
        Yaml::Array(items) => Value::Array(items.iter().map(to_json).collect::<Result<_, _>>()?),
        Yaml::Hash(entries) => {
            let mut map = Map::new();
            for (key, value) in entries {
                let key = match key {
                    Yaml::String(key) => key.clone(),
                    Yaml::Integer(key) => key.to_string(),
                    _ => return Err("a key is not plain text".into()),
                };
                map.insert(key, to_json(value)?);
            }
            Value::Object(map)
        }
        Yaml::Null => Value::Null,
        Yaml::Alias(_) | Yaml::BadValue => return Err("it uses an unsupported YAML feature".into()),
    })
}

/// Merges maps key by key; anything else, lists included, is replaced.
fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                merge(base.entry(key).or_insert(Value::Null), value);
            }
        }
        // An empty file or an empty section keeps the defaults.
        (Value::Object(_), Value::Null) => {}
        (base, over) => *base = over,
    }
}

type Issues = Vec<String>;

/// A map being read. Every key must be taken; leftovers are reported as unknown.
struct Section {
    path: String,
    map: Map<String, Value>,
}

impl Section {
    fn new(value: Value, path: &str, issues: &mut Issues) -> Self {
        let map = match value {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => {
                issues.push(format!("{path}: must be a map"));
                Map::new()
            }
        };
        Self { path: path.to_owned(), map }
    }

    fn at(&self, key: &str) -> String {
        if self.path.is_empty() { key.to_owned() } else { format!("{}.{key}", self.path) }
    }

    /// Takes a value; an explicit `null` counts as missing.
    fn take(&mut self, key: &str) -> Option<Value> {
        self.map.remove(key).filter(|value| !value.is_null())
    }

    fn section(&mut self, key: &str, issues: &mut Issues) -> Section {
        Section::new(self.take(key).unwrap_or_default(), &self.at(key), issues)
    }

    fn list(&mut self, key: &str, issues: &mut Issues) -> Vec<Value> {
        match self.take(key) {
            None => Vec::new(),
            Some(Value::Array(items)) => items,
            Some(_) => {
                issues.push(format!("{}: must be a list", self.at(key)));
                Vec::new()
            }
        }
    }

    fn boolean(&mut self, key: &str, default: bool, issues: &mut Issues) -> bool {
        match self.take(key) {
            None => default,
            Some(Value::Bool(flag)) => flag,
            Some(_) => {
                issues.push(format!("{}: must be true or false", self.at(key)));
                default
            }
        }
    }

    fn optional_text(&mut self, key: &str, issues: &mut Issues) -> Option<String> {
        let value = self.take(key)?;
        text(&value, &self.at(key), issues)
    }

    fn text(&mut self, key: &str, issues: &mut Issues) -> String {
        if !self.map.get(key).is_some_and(|value| !value.is_null()) {
            issues.push(format!("{}: is required", self.at(key)));
        }
        self.optional_text(key, issues).unwrap_or_default()
    }

    /// Reads a whole number, also accepted as a quoted string.
    fn number(&mut self, key: &str, default: u64, min: u64, max: u64, issues: &mut Issues) -> u64 {
        let Some(value) = self.take(key) else { return default };
        let number = match &value {
            Value::Number(number) => number.as_u64(),
            Value::String(text) => text.trim().parse().ok(),
            _ => None,
        };
        number.filter(|number| (min..=max).contains(number)).unwrap_or_else(|| {
            issues
                .push(format!("{}: must be a whole number between {min} and {max}", self.at(key)));
            default
        })
    }

    fn finish(self, issues: &mut Issues) {
        for key in self.map.keys() {
            issues.push(format!("{}: unknown key", self.at(key)));
        }
    }
}

fn text(value: &Value, path: &str, issues: &mut Issues) -> Option<String> {
    let problem = match value {
        Value::String(text) if !text.trim().is_empty() => return Some(text.trim().to_owned()),
        Value::String(_) => "must not be empty",
        Value::Number(_) | Value::Bool(_) => "must be text; write it between quotes",
        _ => "must be text",
    };
    issues.push(format!("{path}: {problem}"));
    None
}

fn check_secret_characters(secret: &str, path: &str, issues: &mut Issues) {
    if secret.contains(|c: char| c.is_whitespace() || c.is_control()) {
        issues.push(format!("{path}: must not contain whitespace or control characters"));
    }
}

fn check_secret_strength(secret: &str, path: &str, surface: &str, issues: &mut Issues) {
    let length = secret.chars().count();
    if length < MIN_SECRET_LENGTH {
        issues.push(format!(
            "{path}: must be at least {MIN_SECRET_LENGTH} characters when {surface} is enabled"
        ));
    }
    // Separators and case are ignored so that padded placeholders do not slip through.
    let normalized: String = secret
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && !"._-".contains(*c))
        .collect();
    if PLACEHOLDERS.iter().any(|placeholder| normalized.contains(placeholder)) {
        issues.push(format!("{path}: must not be a placeholder when {surface} is enabled"));
    }
    if secret.chars().collect::<HashSet<_>>().len() < MIN_SECRET_DIVERSITY {
        issues.push(format!(
            "{path}: must contain at least {MIN_SECRET_DIVERSITY} distinct characters when {surface} is enabled"
        ));
    }
}

fn check_provider(url: &str, path: &str, allow_insecure: bool, issues: &mut Issues) {
    let uri = url.parse::<Uri>().ok();
    let scheme = uri.as_ref().and_then(Uri::scheme_str);
    let authority = uri.as_ref().and_then(Uri::authority);
    let (Some(scheme @ ("http" | "https")), Some(authority)) = (scheme, authority) else {
        issues.push(format!("{path}: must be a valid http(s) URL"));
        return;
    };
    if authority.as_str().contains('@') {
        issues.push(format!("{path}: must not include credentials in the URL"));
    }
    if scheme == "http" && !allow_insecure {
        issues.push(format!(
            "{path}: must use https unless security.allowInsecureIpProviders is enabled"
        ));
    }
}

fn validate(raw: &Value) -> Result<Config, Issues> {
    let mut issues = Issues::new();
    let issues = &mut issues;
    let mut root = Section::new(raw.clone(), "", issues);

    let mut server = root.section("server", issues);
    let port = server.number("port", 3000, 1, 65_535, issues) as u16;
    let host = server.optional_text("host", issues).unwrap_or_else(|| "0.0.0.0".into());
    let trust_proxy = server.boolean("trustProxy", false, issues);
    let log_level = server.optional_text("logLevel", issues).unwrap_or_else(|| "info".into());
    let log_level = Level::parse(&log_level).unwrap_or_else(|| {
        issues.push(
            "server.logLevel: must be fatal, error, warn, info, debug, trace or silent".into(),
        );
        Level::Info
    });
    server.finish(issues);

    let mut security = root.section("security", issues);
    let api_key = security.text("apiKey", issues);
    let allow_legacy = security.boolean("allowLegacyGlobalAccountTokens", false, issues);
    let allow_insecure = security.boolean("allowInsecureIpProviders", false, issues);
    security.finish(issues);

    let mut section = root.section("ondemand", issues);
    let ondemand = section.boolean("enabled", true, issues);
    section.finish(issues);

    let mut section = root.section("scheduler", issues);
    let scheduler = section.boolean("enabled", true, issues);
    let interval = section.number("interval", 600, 10, 2_147_483, issues);
    section.finish(issues);

    let mut section = root.section("ui", issues);
    let ui = section.boolean("enabled", true, issues);
    let history_size = section.number("historySize", 500, 1, 10_000, issues) as usize;
    let refresh_seconds = section.number("refreshSeconds", 10, 1, 3600, issues);
    section.finish(issues);

    check_secret_characters(&api_key, "security.apiKey", issues);
    // With both surfaces off nothing uses the key, so a placeholder is harmless.
    if (ondemand || ui) && !api_key.is_empty() {
        check_secret_strength(&api_key, "security.apiKey", "the API or UI", issues);
    }

    let mut ip_providers = Vec::new();
    for (index, value) in root.list("ipProviders", issues).iter().enumerate() {
        let path = format!("ipProviders.{index}");
        if let Some(url) = text(value, &path, issues) {
            check_provider(&url, &path, allow_insecure, issues);
            ip_providers.push(url);
        }
    }
    if ip_providers.is_empty() {
        issues.push("ipProviders: must contain at least one URL".into());
    }

    let mut accounts = Vec::new();
    let (mut ids, mut tokens) = (HashSet::new(), HashSet::new());
    for (index, value) in root.list("accounts", issues).into_iter().enumerate() {
        let account = validate_account(value, &format!("accounts.{index}"), issues);
        if !ids.insert(account.id.clone()) && !account.id.is_empty() {
            issues.push(format!("accounts.{index}.id: must be unique"));
        }
        if let Some(token) = &account.token {
            let path = format!("accounts.{index}.token");
            // Only the on-demand API accepts account tokens, and never those of disabled accounts.
            if ondemand && account.enabled {
                check_secret_strength(token, &path, "the API", issues);
            }
            if !tokens.insert(token.clone()) {
                issues.push(format!("{path}: must be unique"));
            }
            if *token == api_key {
                issues.push(format!("{path}: must differ from security.apiKey"));
            }
        }
        accounts.push(account);
    }
    root.finish(issues);

    if !issues.is_empty() {
        return Err(std::mem::take(issues));
    }
    Ok(Config {
        port,
        host,
        log_level,
        trust_proxy,
        api_key,
        allow_legacy_global_account_tokens: allow_legacy,
        ondemand,
        scheduler,
        interval: Duration::from_secs(interval),
        ui,
        history_size,
        refresh_seconds,
        ip_providers,
        accounts,
    })
}

fn validate_account(value: Value, path: &str, issues: &mut Issues) -> Account {
    let mut section = Section::new(value, path, issues);
    let id = section.text("id", issues);
    let enabled = section.boolean("enabled", true, issues);
    if section.optional_text("provider", issues).is_some_and(|provider| provider != "ovh") {
        issues.push(format!("{path}.provider: must be ovh"));
    }
    let token = section.optional_text("token", issues);
    if let Some(token) = &token {
        check_secret_characters(token, &format!("{path}.token"), issues);
    }
    let strategy = match section.optional_text("recordStrategy", issues).as_deref() {
        None | Some("all") => Strategy::All,
        Some("single") => Strategy::Single,
        Some("fail") => Strategy::Fail,
        Some(_) => {
            issues.push(format!("{path}.recordStrategy: must be all, single or fail"));
            Strategy::All
        }
    };

    let mut keys = section.section("credentials", issues);
    let endpoint = keys.text("endpoint", issues);
    let api_url = ENDPOINTS.iter().find(|(name, _)| *name == endpoint).map(|(_, url)| *url);
    if api_url.is_none() && !endpoint.is_empty() {
        issues.push(format!("{path}.credentials.endpoint: unsupported OVH endpoint"));
    }
    let credentials = Credentials {
        api_url: api_url.unwrap_or_default().to_owned(),
        app_key: keys.text("appKey", issues),
        app_secret: keys.text("appSecret", issues),
        consumer_key: keys.text("consumerKey", issues),
        timeout: Duration::from_millis(keys.number("timeout", 30_000, 1, 2_147_483_647, issues)),
    };
    // These two travel in HTTP headers.
    check_secret_characters(&credentials.app_key, &format!("{path}.credentials.appKey"), issues);
    check_secret_characters(
        &credentials.consumer_key,
        &format!("{path}.credentials.consumerKey"),
        issues,
    );
    keys.finish(issues);

    let domains = section
        .list("domains", issues)
        .into_iter()
        .enumerate()
        .map(|(index, value)| validate_domain(value, &format!("{path}.domains.{index}"), issues))
        .collect();
    section.finish(issues);

    Account { id, enabled, token, strategy, credentials, domains }
}

fn validate_domain(value: Value, path: &str, issues: &mut Issues) -> Domain {
    let mut section = Section::new(value, path, issues);
    let name = section.text("name", issues);
    let mut subdomains = Vec::new();
    for (index, value) in section.list("subdomains", issues).iter().enumerate() {
        let path = format!("{path}.subdomains.{index}");
        let subdomain = match value {
            // Legacy shape: `- www: something` means `www`.
            Value::Object(map) if map.len() == 1 => map.keys().next().cloned(),
            Value::Object(_) => {
                issues.push(format!("{path}: must have exactly one key"));
                None
            }
            value => text(value, &path, issues),
        };
        subdomains.extend(subdomain.map(|name| if name == "@" { String::new() } else { name }));
    }
    section.finish(issues);
    Domain { name, subdomains }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: &str = "0123456789abcdef0123456789abcdef";
    const TOKEN: &str = "fedcba9876543210fedcba9876543210";

    fn base() -> Value {
        json!({
            "security": {"apiKey": KEY},
            "ipProviders": ["https://ip.example"],
            "accounts": [{
                "id": "acc1",
                "token": TOKEN,
                "credentials": {
                    "endpoint": "ovh-eu",
                    "appKey": "APPKEY_VALUE",
                    "appSecret": "APPSECRET_VALUE",
                    "consumerKey": "CONSUMER_VALUE",
                },
                "domains": [{"name": "example.com", "subdomains": ["@", "*", {"www": "x"}]}],
            }],
        })
    }

    fn with(pointer: &str, value: Value) -> Value {
        let mut raw = base();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        match raw.pointer_mut(parent).unwrap() {
            Value::Array(items) => items[key.parse::<usize>().unwrap()] = value,
            Value::Object(map) => {
                map.insert(key.into(), value);
            }
            _ => unreachable!(),
        }
        raw
    }

    fn error(raw: &Value) -> String {
        validate(raw).err().expect("must be rejected").join("; ")
    }

    #[test]
    fn applies_defaults_and_normalizes_subdomains() {
        let config = validate(&base()).ok().unwrap();
        assert_eq!((config.port, config.host.as_str()), (3000, "0.0.0.0"));
        assert_eq!(config.interval, Duration::from_secs(600));
        assert!(config.ondemand && config.scheduler && config.ui && !config.trust_proxy);
        assert_eq!((config.history_size, config.refresh_seconds), (500, 10));
        let account = &config.accounts[0];
        assert!(account.enabled);
        assert_eq!(account.strategy, Strategy::All);
        assert_eq!(account.credentials.api_url, "https://eu.api.ovh.com/1.0");
        assert_eq!(account.credentials.timeout, Duration::from_secs(30));
        assert_eq!(account.domains[0].subdomains, ["", "*", "www"]);
    }

    #[test]
    fn rejects_invalid_values_with_their_path() {
        for (pointer, value, expected) in [
            ("/other", json!(1), "other: unknown key"),
            ("/server", json!({"prot": 1}), "server.prot: unknown key"),
            ("/server", json!({"port": 0}), "server.port"),
            ("/server", json!({"port": "x"}), "server.port"),
            ("/server", json!({"logLevel": "loud"}), "server.logLevel"),
            ("/server", json!({"trustProxy": "yes"}), "server.trustProxy"),
            ("/scheduler", json!({"interval": 9}), "scheduler.interval"),
            ("/scheduler", json!({"interval": 10.5}), "scheduler.interval"),
            ("/scheduler", json!({"interval": 2_147_484}), "scheduler.interval"),
            ("/ui", json!({"historySize": 0}), "ui.historySize"),
            ("/ui", json!({"refreshSeconds": 3601}), "ui.refreshSeconds"),
            ("/ipProviders", json!([]), "ipProviders: must contain"),
            ("/ipProviders", json!(["ftp://x"]), "ipProviders.0: must be a valid"),
            ("/ipProviders", json!(["http://x"]), "ipProviders.0: must use https"),
            ("/ipProviders", json!(["https://u:p@x"]), "ipProviders.0: must not include"),
            ("/accounts/0/recordStrategy", json!("some"), "accounts.0.recordStrategy"),
            ("/accounts/0/provider", json!("aws"), "accounts.0.provider"),
            ("/accounts/0/credentials/endpoint", json!("ovh-xx"), "credentials.endpoint"),
            ("/accounts/0/credentials/timeout", json!(0), "credentials.timeout"),
            ("/accounts/0/credentials/appKey", json!(null), "appKey: is required"),
            ("/accounts/0/credentials/appKey", json!(1234), "write it between quotes"),
            ("/accounts/0/token", json!(KEY), "must differ from security.apiKey"),
            ("/accounts/0/domains/0/subdomains", json!([{"a": "", "b": ""}]), "exactly one key"),
        ] {
            let message = error(&with(pointer, value));
            assert!(message.contains(expected), "{pointer}: {message}");
        }
    }

    #[test]
    fn rejects_duplicate_accounts() {
        let mut raw = base();
        let copy = raw["accounts"][0].clone();
        raw["accounts"].as_array_mut().unwrap().push(copy);
        assert_eq!(error(&raw), "accounts.1.id: must be unique; accounts.1.token: must be unique");
    }

    #[test]
    fn rejects_weak_secrets_only_while_they_are_usable() {
        let weak = [
            ("change-me", "placeholder"),
            ("change-me-change-me-change-me-0123456789", "placeholder"),
            ("0123456789abcdef0123456789abcde", "at least 32"),
            ("abababababababababababababababababab", "distinct"),
            ("0123456789abcdef 0123456789abcdef", "whitespace"),
        ];
        for (secret, expected) in weak {
            for pointer in ["/security/apiKey", "/accounts/0/token"] {
                assert!(
                    error(&with(pointer, json!(secret))).contains(expected),
                    "{pointer} {secret}"
                );
            }
        }

        let mut off = with("/security/apiKey", json!("change-me"));
        off["accounts"][0]["token"] = json!("weak");
        off["ondemand"] = json!({"enabled": false});
        assert!(error(&off).contains("security.apiKey"), "the UI still uses the key");
        off["ui"] = json!({"enabled": false});
        assert!(validate(&off).is_ok());

        let mut disabled = with("/accounts/0/token", json!("weak"));
        disabled["accounts"][0]["enabled"] = json!(false);
        assert!(validate(&disabled).is_ok());
    }

    #[test]
    fn allows_plain_http_providers_when_asked() {
        let mut raw = with("/ipProviders", json!(["http://ip.example"]));
        raw["security"]["allowInsecureIpProviders"] = json!(true);
        assert!(validate(&raw).is_ok());
    }

    #[test]
    fn never_echoes_values() {
        let mut raw = base();
        raw["accounts"][0]["credentials"]["endpoint"] = json!("SECRET_VALUE");
        raw["accounts"][0]["recordStrategy"] = json!("SECRET_VALUE");
        raw["security"]["apiKey"] = json!("SECRET_VALUE with spaces");
        raw["ipProviders"] = json!(["SECRET_VALUE"]);
        assert!(!error(&raw).contains("SECRET_VALUE"));
    }

    #[test]
    fn merges_files_and_environment() {
        let dir = std::env::temp_dir().join(format!("ovh-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let load = |json| load_from(&dir, json).map(|config| config.port);

        assert!(load(None).unwrap_err().contains("there is no local.yml"));

        let file = dir.join("local.yml");
        std::fs::write(&file, format!("security:\n  apiKey: {KEY}\nserver:\n  port: 4000\nui:\n"))
            .unwrap();
        assert_eq!(load(None), Ok(4000));
        assert_eq!(load(Some(r#"{"server": {"port": 5000}}"#)), Ok(5000));
        assert_eq!(load(Some("{SECRET")).unwrap_err(), "Cannot parse CONFIG_JSON: line 1 column 2");

        std::fs::write(&file, "security:\n  apiKey: \"SECRET\n x: [").unwrap();
        let message = load(None).unwrap_err();
        assert!(message.contains("local.yml: invalid YAML near line"), "{message}");
        assert!(!message.contains("SECRET"), "{message}");

        std::fs::write(dir.join("local.yaml"), "").unwrap();
        assert!(load(None).unwrap_err().starts_with("Both local.yml and local.yaml"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
