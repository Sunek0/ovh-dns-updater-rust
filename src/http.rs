//! HTTP server: UI, status API with SSE, on-demand API and the routes for routers.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::Listener;
use axum::{Json, Router};
use futures_util::stream;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::{Service, service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use serde::Serialize;
use serde_json::json;
use tokio::sync::watch;

use crate::config::Config;
use crate::log;
use crate::state::{Action, Event, EventFilter, Snapshot, StateStore, Trigger};
use crate::updater::{SyncReport, Updater};
use crate::util::{is_public_ipv4, iso, now_ms, parse_ipv4, secret_eq};

const WINDOW: Duration = Duration::from_secs(60);
/// Requests allowed per client, route and window; also failed logins per client and window.
const MAX_PER_WINDOW: u32 = 10;
/// Bound on tracked clients, so requests cannot grow memory without limit.
const MAX_TRACKED: usize = 1000;
/// The router routes carry a secret in the path.
const MAX_TOKEN_LENGTH: usize = 512;

/// Time to receive the headers of a request, which is also how long an idle connection may live.
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

const STREAM_DEBOUNCE: Duration = Duration::from_millis(150);
const STREAM_HEARTBEAT: Duration = Duration::from_secs(20);

const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                   img-src 'self' data:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

struct App {
    config: Arc<Config>,
    updater: Arc<Updater>,
    store: Arc<StateStore>,
    logins: Windows<IpAddr>,
    requests: Windows<(&'static str, IpAddr)>,
    stop: watch::Receiver<bool>,
}

type Shared = State<Arc<App>>;

pub fn router(
    config: Arc<Config>,
    updater: Arc<Updater>,
    store: Arc<StateStore>,
    stop: watch::Receiver<bool>,
) -> Router {
    let mut api = Router::new();
    if config.ondemand {
        api = api
            .route("/public-ip", get(public_ip))
            .route("/sync", post(sync_all))
            .route("/accounts/{id}/sync", post(sync_account))
            .route("/{token}/checkip", get(check_ip))
            .route("/{token}/setip/{ip}", get(set_ip));
    }
    if config.ui {
        api = api
            .route("/status", get(status))
            .route("/events", get(events))
            .route("/stream", get(stream_updates));
    }

    let mut router = Router::new()
        .route("/health", get(|| async { Json(json!({ "status": "ok" })) }))
        .nest("/api", api.layer(middleware::map_response(api_headers)));
    if config.ui {
        router = router
            .route(
                "/",
                get(|| asset("text/html", "no-store", include_bytes!("../public/index.html"))),
            )
            .route(
                "/styles.css",
                get(|| asset("text/css", "no-cache", include_bytes!("../public/styles.css"))),
            )
            .route(
                "/theme.js",
                get(|| asset("text/javascript", "no-cache", include_bytes!("../public/theme.js"))),
            )
            .route(
                "/app.js",
                get(|| asset("text/javascript", "no-cache", include_bytes!("../public/app.js"))),
            );
    }

    let app = App {
        config,
        updater,
        store,
        logins: Windows::default(),
        requests: Windows::default(),
        stop,
    };
    router
        .fallback(|| async { error(StatusCode::NOT_FOUND, "Not found") })
        .layer(middleware::from_fn(reject_head_on_api))
        .with_state(Arc::new(app))
}

/// Runs the server until `stop` changes and open requests are done.
///
/// `axum::serve` never closes a connection that stays silent, so a few idle clients could use up
/// every one available.
pub async fn serve(
    mut listener: tokio::net::TcpListener,
    router: Router,
    header_timeout: Duration,
    mut stop: watch::Receiver<bool>,
) {
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new()).header_read_timeout(header_timeout);
    let connections = GracefulShutdown::new();
    let mut stopped = std::pin::pin!(async move {
        let _ = stop.wait_for(|stop| *stop).await;
    });

    loop {
        // axum's `accept` handles errors: it waits when there are no file descriptors left.
        let (stream, peer) = tokio::select! {
            accepted = Listener::accept(&mut listener) => accepted,
            () = &mut stopped => break,
        };
        let service = TowerToHyperService::new(router.clone());
        let service = service_fn(move |mut request: hyper::Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(peer));
            service.call(request)
        });
        tokio::spawn(connections.watch(http.serve_connection(TokioIo::new(stream), service)));
    }
    drop(listener);
    connections.shutdown().await;
}

// --- Responses ---------------------------------------------------------------------------------

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn too_many_requests(wait: Duration) -> Response {
    let mut response = error(StatusCode::TOO_MANY_REQUESTS, "Too many requests");
    let seconds = wait.as_secs_f64().ceil() as u64;
    response.headers_mut().insert(header::RETRY_AFTER, seconds.into());
    response
}

async fn asset(kind: &'static str, cache: &'static str, body: &'static [u8]) -> Response {
    let headers = [
        (header::CONTENT_TYPE, format!("{kind}; charset=utf-8")),
        (header::CACHE_CONTROL, cache.into()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        (header::X_FRAME_OPTIONS, "DENY".into()),
        (header::REFERRER_POLICY, "no-referrer".into()),
        (header::CONTENT_SECURITY_POLICY, CSP.into()),
    ];
    (headers, body).into_response()
}

async fn api_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

/// axum answers HEAD with the GET handler, and some of those start a sync.
async fn reject_head_on_api(request: Request, next: Next) -> Response {
    if request.method() == Method::HEAD && request.uri().path().starts_with("/api/") {
        return error(StatusCode::NOT_FOUND, "Not found");
    }
    next.run(request).await
}

// --- Limits and authentication -----------------------------------------------------------------

/// Fixed-window counters.
struct Windows<K>(Mutex<HashMap<K, (u32, Instant)>>);

impl<K> Default for Windows<K> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: std::hash::Hash + Eq + Copy> Windows<K> {
    /// Time left until the client may try again, if it has used up its window.
    fn blocked(&self, key: K, now: Instant) -> Option<Duration> {
        let windows = crate::util::lock(&self.0);
        let (count, ends) = windows.get(&key)?;
        (*count >= MAX_PER_WINDOW && *ends > now).then(|| *ends - now)
    }

    fn count(&self, key: K, now: Instant) {
        let mut windows = crate::util::lock(&self.0);
        if let Some((count, ends)) = windows.get_mut(&key)
            && *ends > now
        {
            *count += 1;
            return;
        }
        if windows.len() >= MAX_TRACKED {
            windows.retain(|_, (_, ends)| *ends > now);
        }
        if windows.len() >= MAX_TRACKED
            && let Some(oldest) =
                windows.iter().min_by_key(|(_, (_, ends))| *ends).map(|(key, _)| *key)
        {
            windows.remove(&oldest);
        }
        windows.insert(key, (1, now + WINDOW));
    }
}

enum Access {
    /// The master key: every account.
    All,
    Account(String),
}

impl App {
    fn client(&self, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
        // The last address is the one the proxy added. The client can write any before it.
        let forwarded = || {
            let value = headers.get_all("x-forwarded-for").iter().next_back()?.to_str().ok()?;
            value.rsplit(',').next()?.trim().parse().ok()
        };
        let forwarded = if self.config.trust_proxy { forwarded() } else { None };
        forwarded.unwrap_or(peer.ip()).to_canonical()
    }

    /// Checks the bearer key or, on the router routes, the secret in the path.
    fn authorize(
        &self,
        headers: &HeaderMap,
        client: IpAddr,
        path_token: Option<&str>,
    ) -> Result<Access, Response> {
        let now = Instant::now();
        // Checked first: a blocked client must not learn whether a guess was right.
        if let Some(wait) = self.logins.blocked(client, now) {
            return Err(too_many_requests(wait));
        }

        let key = &self.config.api_key;
        if bearer(headers).is_some_and(|token| secret_eq(token, key)) {
            return Ok(Access::All);
        }
        if let Some(token) = path_token.filter(|token| token.len() <= MAX_TOKEN_LENGTH) {
            if secret_eq(token, key) {
                return Ok(Access::All);
            }
            let account = self.config.accounts.iter().find(|account| {
                account.enabled && account.token.as_deref().is_some_and(|own| secret_eq(own, token))
            });
            if let Some(account) = account {
                return Ok(if self.config.allow_legacy_global_account_tokens {
                    Access::All
                } else {
                    Access::Account(account.id.clone())
                });
            }
        }

        self.logins.count(client, now);
        Err(error(StatusCode::UNAUTHORIZED, "Unauthorized"))
    }

    fn limit(&self, route: &'static str, client: IpAddr) -> Result<(), Response> {
        let now = Instant::now();
        if let Some(wait) = self.requests.blocked((route, client), now) {
            return Err(too_many_requests(wait));
        }
        self.requests.count((route, client), now);
        Ok(())
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut parts = headers.get(header::AUTHORIZATION)?.to_str().ok()?.split_whitespace();
    let (scheme, token) = (parts.next()?, parts.next()?);
    (scheme.eq_ignore_ascii_case("bearer") && parts.next().is_none()).then_some(token)
}

// --- On-demand API -----------------------------------------------------------------------------

type Peer = ConnectInfo<SocketAddr>;

async fn public_ip(
    State(app): Shared,
    ConnectInfo(peer): Peer,
    headers: HeaderMap,
) -> Result<Response, Response> {
    app.limit("public-ip", app.client(&headers, peer))?;
    match app.updater.public_ip().await {
        Ok(ip) => Ok(Json(json!({ "ip": ip })).into_response()),
        Err(_) => Err(error(StatusCode::BAD_GATEWAY, "IP detection failed")),
    }
}

async fn sync_all(
    State(app): Shared,
    ConnectInfo(peer): Peer,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let client = app.client(&headers, peer);
    app.authorize(&headers, client, None)?;
    app.limit("sync", client)?;
    sync(&app, Access::All, None).await
}

async fn sync_account(
    State(app): Shared,
    ConnectInfo(peer): Peer,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let client = app.client(&headers, peer);
    app.authorize(&headers, client, None)?;
    app.limit("account-sync", client)?;
    if !app.updater.has_account(&id) {
        return Err(error(StatusCode::NOT_FOUND, "Account not found"));
    }
    #[derive(Serialize)]
    struct Synced {
        message: &'static str,
        #[serde(flatten)]
        report: SyncReport,
    }
    let report = app.updater.sync(Some(id), None, Trigger::Ondemand).await;
    match report {
        Ok(report) => Ok(Json(Synced { message: "Synced", report }).into_response()),
        Err(cause) => Err(sync_error(&cause, "Account sync failed")),
    }
}

async fn check_ip(
    State(app): Shared,
    ConnectInfo(peer): Peer,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Response, Response> {
    let client = app.client(&headers, peer);
    let access = app.authorize(&headers, client, Some(&token))?;
    app.limit("checkip", client)?;
    sync(&app, access, None).await
}

async fn set_ip(
    State(app): Shared,
    ConnectInfo(peer): Peer,
    headers: HeaderMap,
    Path((token, ip)): Path<(String, String)>,
) -> Result<Response, Response> {
    let client = app.client(&headers, peer);
    let access = app.authorize(&headers, client, Some(&token))?;
    app.limit("setip", client)?;
    let Some(ip) = parse_ipv4(&ip) else {
        return Err(error(StatusCode::BAD_REQUEST, "Invalid IPv4 address"));
    };
    if !is_public_ipv4(ip) {
        return Err(error(StatusCode::BAD_REQUEST, "Not a public IPv4 address"));
    }
    sync(&app, access, Some(ip.to_string())).await
}

async fn sync(app: &App, access: Access, ip: Option<String>) -> Result<Response, Response> {
    let (account, message) = match access {
        Access::All => (None, "Sync failed"),
        Access::Account(id) => (Some(id), "Account sync failed"),
    };
    match app.updater.sync(account, ip, Trigger::Ondemand).await {
        Ok(report) => Ok(Json(report).into_response()),
        Err(cause) => Err(sync_error(&cause, message)),
    }
}

fn sync_error(cause: &str, message: &str) -> Response {
    log!(Error, "On-demand sync failed", error = cause);
    error(StatusCode::BAD_GATEWAY, message)
}

// --- Status API --------------------------------------------------------------------------------

type Params = Query<HashMap<String, String>>;

async fn status(
    State(app): Shared,
    ConnectInfo(peer): Peer,
    headers: HeaderMap,
) -> Result<Json<Snapshot>, Response> {
    app.authorize(&headers, app.client(&headers, peer), None)?;
    Ok(Json(app.store.snapshot()))
}

async fn events(
    State(app): Shared,
    ConnectInfo(peer): Peer,
    headers: HeaderMap,
    Query(params): Params,
) -> Result<Response, Response> {
    app.authorize(&headers, app.client(&headers, peer), None)?;
    let filter = parse_filter(params)?;
    Ok(Json(app.store.events(&filter)).into_response())
}

fn parse_filter(mut params: HashMap<String, String>) -> Result<EventFilter, Response> {
    let bad = |message| error(StatusCode::BAD_REQUEST, message);
    let mut take = |key| params.remove(key).filter(|value| !value.is_empty());
    Ok(EventFilter {
        limit: take("limit")
            .map(|value| value.parse().ok().filter(|limit| *limit > 0))
            .map(|limit| limit.ok_or_else(|| bad("Invalid limit")))
            .transpose()?,
        offset: match take("offset") {
            Some(value) => value.parse().map_err(|_| bad("Invalid offset"))?,
            None => 0,
        },
        action: take("type")
            .map(|value| serde_json::from_value::<Action>(value.into()))
            .transpose()
            .map_err(|_| bad("Invalid event type"))?,
        account: take("account"),
        domain: take("domain"),
    })
}

#[derive(Serialize)]
struct StreamUpdate {
    snapshot: Snapshot,
    events: Vec<Event>,
    total: usize,
}

struct Stream {
    store: Arc<StateStore>,
    filter: EventFilter,
    changes: watch::Receiver<()>,
    stop: watch::Receiver<bool>,
    last_event: Option<u64>,
}

/// Server-Sent Events: a `bootstrap`, then an `update` per burst of changes, plus heartbeats.
///
/// Each message is built when the connection can take it, so a slow client gets fewer, fuller
/// updates instead of a growing queue.
async fn stream_updates(
    State(app): Shared,
    ConnectInfo(peer): Peer,
    headers: HeaderMap,
    Query(params): Params,
) -> Result<Response, Response> {
    app.authorize(&headers, app.client(&headers, peer), None)?;
    let stream = Stream {
        store: app.store.clone(),
        filter: parse_filter(params)?,
        changes: app.store.subscribe(),
        stop: app.stop.clone(),
        last_event: None,
    };
    let body = Body::from_stream(stream::unfold(stream, |mut stream| async move {
        let message = stream.next().await?;
        Some((Ok::<_, Infallible>(message), stream))
    }));
    let headers = [
        (header::CONTENT_TYPE.as_str(), "text/event-stream; charset=utf-8"),
        (header::CACHE_CONTROL.as_str(), "no-store, no-transform"),
        ("x-accel-buffering", "no"),
    ];
    Ok((headers, body).into_response())
}

impl Stream {
    async fn next(&mut self) -> Option<String> {
        if *self.stop.borrow() {
            return None;
        }
        let Some(last) = self.last_event else {
            let (_, last) = self.store.events_since(&self.filter, u64::MAX);
            self.last_event = Some(last);
            let page = self.store.events(&self.filter);
            return Some(self.message("bootstrap", page.events, page.total));
        };

        tokio::select! {
            changed = self.changes.changed() => changed.ok()?,
            _ = self.stop.changed() => return None,
            () = tokio::time::sleep(STREAM_HEARTBEAT) => {
                return Some(format!("event: heartbeat\ndata: {{\"time\":\"{}\"}}\n\n", iso(now_ms())));
            }
        }
        // A sync makes many changes at once; send them together.
        tokio::select! {
            () = tokio::time::sleep(STREAM_DEBOUNCE) => {}
            _ = self.stop.changed() => return None,
        }
        self.changes.mark_unchanged();
        let (events, last) = self.store.events_since(&self.filter, last);
        self.last_event = Some(last);
        let total = self.store.events(&EventFilter { limit: Some(1), ..self.filter.clone() }).total;
        Some(self.message("update", events, total))
    }

    fn message(&self, name: &str, events: Vec<Event>, total: usize) -> String {
        let update = StreamUpdate { snapshot: self.store.snapshot(), events, total };
        let data = serde_json::to_string(&update).expect("status is plain data");
        format!("event: {name}\ndata: {data}\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_block_and_expire() {
        let windows = Windows::default();
        let now = Instant::now();
        for _ in 0..MAX_PER_WINDOW {
            assert_eq!(windows.blocked(1, now), None);
            windows.count(1, now);
        }
        assert_eq!(windows.blocked(1, now), Some(WINDOW));
        assert_eq!(windows.blocked(2, now), None);
        assert_eq!(windows.blocked(1, now + WINDOW), None);
        windows.count(1, now + WINDOW);
        assert_eq!(windows.blocked(1, now + WINDOW), None);
    }

    #[test]
    fn windows_forget_the_oldest_client_when_full() {
        let windows = Windows::default();
        let now = Instant::now();
        for client in 0..=MAX_TRACKED {
            windows.count(client, now + Duration::from_millis(client as u64));
        }
        let tracked = windows.0.lock().unwrap();
        assert_eq!(tracked.len(), MAX_TRACKED);
        assert!(!tracked.contains_key(&0));
    }

    #[test]
    fn reads_only_strict_bearer_headers() {
        let read = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, value.parse().unwrap());
            bearer(&headers).map(str::to_owned)
        };
        assert_eq!(read("Bearer abc").as_deref(), Some("abc"));
        assert_eq!(read("bearer  abc").as_deref(), Some("abc"));
        for bad in ["abc", "Basic abc", "Bearer", "Bearer a b"] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }
}
