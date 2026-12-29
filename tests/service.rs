//! The agent's client against a stub of the service's contract, over TLS, and
//! of the metadata service. No engine is needed.

mod authority;

use authority::{Authority, answer_with};
use origin_database_agent::certificate::{Certificate, Served, probe};
use origin_database_agent::config::ServiceConfig;
use origin_database_agent::engine::RunState;
use origin_database_agent::measure::{Counter, Level, Measurements};
use origin_database_agent::service::{self, Certifier, Client, Details, Handle, Source, Timings};
use origin_database_agent::time::parse_utc;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const SECRET_VALUE: &str = "value-that-stays-secret";
const VERIFIER: &str = "verifier-secret";
/// Far enough for every test.
const VALID_UNTIL: &str = "2099-01-01T00:00:00Z";

#[derive(Clone, Debug)]
struct Request {
    /// `GET /path`.
    line: String,
    /// Lower-cased.
    headers: String,
    body: Vec<u8>,
    at: Instant,
}

#[derive(Clone)]
struct Reply {
    status: u16,
    headers: &'static str,
    body: String,
    delay: Duration,
}

fn reply(status: u16, body: impl Into<String>) -> Reply {
    Reply {
        status,
        headers: "",
        body: body.into(),
        delay: Duration::ZERO,
    }
}

fn desired_body() -> String {
    json!({
        "engine": "postgresql",
        "engine_version": "18",
        "parameters": {"max_connections": 200, "work_mem": SECRET_VALUE, "jit": false},
        "a_field_of_later": {"nested": [1]},
    })
    .to_string()
}

fn refusal_body(code: &str) -> String {
    json!({"error": {"code": code, "message": "no", "violations":
        [{"field": "health", "cause": "is unavailable while the engine isn't running"}]}})
    .to_string()
}

/// What the service answers: the queued replies first, then the usual ones.
#[derive(Default)]
struct Script {
    desired: VecDeque<Reply>,
    reports: VecDeque<Reply>,
    /// Without one queued, the request is signed.
    certificates: VecDeque<Reply>,
    /// Of the certificates signed, when the next is to be asked for.
    renew_after: Option<&'static str>,
}

#[derive(Default)]
struct Stub {
    script: Mutex<Script>,
    requests: Mutex<Vec<Request>>,
    tokens: AtomicU32,
    authority: Authority,
}

impl Stub {
    fn answer(&self, request: &Request) -> Reply {
        let mut script = self.script.lock().unwrap();
        let line = request.line.as_str();
        // The desired state's query names the password's version.
        let path = match line.split_once('?') {
            Some((path, _)) if path.starts_with("GET /v1/") => path,
            _ => line,
        };
        match path {
            "PUT /latest/api/token" => reply(200, "session-secret"),
            "GET /latest/meta-data/service-account/token?audience=origincloud:database-agent" => {
                let n = self.tokens.fetch_add(1, Ordering::SeqCst) + 1;
                reply(200, format!("token-secret-{n}"))
            }
            "GET /v1/agent/desiredState" => script
                .desired
                .pop_front()
                .unwrap_or_else(|| reply(200, desired_body())),
            "POST /v1/agent/reports" => {
                script.reports.pop_front().unwrap_or_else(|| reply(204, ""))
            }
            "POST /v1/agent/certificates" => script.certificates.pop_front().unwrap_or_else(|| {
                let renew_after = script.renew_after.unwrap_or(VALID_UNTIL);
                reply(
                    200,
                    self.authority
                        .answer(&request.body, renew_after, VALID_UNTIL),
                )
            }),
            _ => reply(404, ""),
        }
    }

    fn requests(&self, line: &str) -> Vec<Request> {
        let all = self.requests.lock().unwrap();
        all.iter()
            .filter(|r| r.line.starts_with(line))
            .cloned()
            .collect()
    }

    fn reports(&self) -> Vec<Value> {
        self.requests("POST /v1/agent/reports")
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }
}

fn serve(stub: &Stub, stream: &mut (impl Read + Write)) -> Option<()> {
    let mut data = Vec::new();
    let mut chunk = [0; 4096];
    let head_end = loop {
        if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = stream.read(&mut chunk).ok().filter(|n| *n > 0)?;
        data.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let (first, headers) = head.split_once("\r\n")?;
    let headers = headers.to_lowercase();
    let length: usize = headers
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map_or(0, |v| v.trim().parse().unwrap());
    while data.len() < head_end + length {
        let n = stream.read(&mut chunk).ok().filter(|n| *n > 0)?;
        data.extend_from_slice(&chunk[..n]);
    }
    let request = Request {
        line: first.trim_end_matches(" HTTP/1.1").to_owned(),
        headers,
        body: data[head_end..].to_vec(),
        at: Instant::now(),
    };
    let reply = stub.answer(&request);
    stub.requests.lock().unwrap().push(request);
    thread::sleep(reply.delay);
    let text = format!(
        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{}",
        reply.status,
        reply.body.len(),
        reply.headers,
        reply.body
    );
    stream.write_all(text.as_bytes()).ok()?;
    stream.flush().ok()
}

/// Listens, and serves each connection with `handle`. Returns the port.
fn listen(handle: impl Fn(TcpStream) + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = Arc::new(handle);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let handle = handle.clone();
            thread::spawn(move || handle(stream));
        }
    });
    port
}

struct Services {
    stub: Arc<Stub>,
    config: ServiceConfig,
    root: Vec<u8>,
}

fn services() -> Services {
    let stub = Arc::new(Stub::default());
    let signed = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let root = signed.cert.der().to_vec();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signed.signing_key.serialize_der()));
    let tls = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(rustls_graviola::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![signed.cert.der().clone()], key)
            .unwrap(),
    );
    let s = stub.clone();
    let api = listen(move |stream| {
        let connection = rustls::ServerConnection::new(tls.clone()).unwrap();
        let mut stream = rustls::StreamOwned::new(connection, stream);
        if serve(&s, &mut stream).is_some() {
            stream.conn.send_close_notify();
            let _ = stream.flush();
        }
    });
    let s = stub.clone();
    let metadata = listen(move |mut stream| {
        serve(&s, &mut stream);
    });
    Services {
        stub,
        config: ServiceConfig {
            endpoint: format!("https://localhost:{api}"),
            metadata_endpoint: format!("http://127.0.0.1:{metadata}"),
        },
        root,
    }
}

/// An engine that is as the test says.
#[derive(Clone)]
struct Engine(Arc<Mutex<RunState>>);

impl Engine {
    fn running() -> Self {
        Engine(Arc::new(Mutex::new(RunState::Running)))
    }
    fn set(&self, state: RunState) {
        *self.0.lock().unwrap() = state;
    }
}

impl Source for Engine {
    fn state(&mut self) -> RunState {
        *self.0.lock().unwrap()
    }
    fn details(&mut self) -> Details {
        Details {
            version: Some("18.4".into()),
            pending_restart: vec!["max_connections".into()],
            failed: false,
        }
    }
}

fn quick() -> Timings {
    Timings {
        interval: Duration::from_millis(200),
        tick: Duration::from_millis(10),
        backoff_first: Duration::from_millis(100),
        backoff_max: Duration::from_millis(400),
        change_gap: Duration::ZERO,
        measure_lead: Duration::from_millis(100),
    }
}

struct Agent {
    handle: Handle,
    engine: Engine,
    log: Arc<Mutex<Vec<String>>>,
    stopping: Arc<AtomicBool>,
}

impl Agent {
    fn start(services: &Services, client: Client, timings: Timings) -> Agent {
        let _ = services;
        let engine = Engine::running();
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = log.clone();
        let stopping: Arc<AtomicBool> = Arc::default();
        let handle = service::spawn(
            client,
            Box::new(engine.clone()),
            ("postgresql".into(), 18),
            stopping.clone(),
            timings,
            Box::new(move |m| sink.lock().unwrap().push(m.to_owned())),
        );
        handle.set_certificate(Some(VALID_UNTIL));
        Agent {
            handle,
            engine,
            log,
            stopping,
        }
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().join("\n")
    }

    /// Neither a token nor a value of a parameter.
    fn assert_log_holds_no_secret(&self) {
        let log = self.log();
        assert!(!log.contains("secret"), "a secret is in the log:\n{log}");
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.handle.finish(Duration::from_secs(5));
    }
}

fn client(services: &Services, timeout: Duration) -> Client {
    Client::with_der_roots(
        &services.config,
        std::slice::from_ref(&services.root),
        timeout,
    )
    .unwrap()
}

fn start(services: &Services) -> Agent {
    Agent::start(services, client(services, Duration::from_secs(5)), quick())
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "waited in vain for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn queue_desired(services: &Services, replies: impl IntoIterator<Item = Reply>) {
    services.stub.script.lock().unwrap().desired.extend(replies);
}

fn queue_reports(services: &Services, replies: impl IntoIterator<Item = Reply>) {
    services.stub.script.lock().unwrap().reports.extend(replies);
}

#[test]
fn reads_the_desired_state_and_reports_with_the_instances_token() {
    let services = services();
    let agent = start(&services);
    wait("two rounds", || services.stub.reports().len() >= 2);

    let mut seen = 0;
    let desired = agent.handle.newer_than(&mut seen).unwrap();
    assert_eq!(desired.engine_version, "18");
    let parameters = desired.parameter_texts();
    assert_eq!(parameters["max_connections"], "200");
    assert_eq!(parameters["jit"], "false");
    assert!(!format!("{desired:?}").contains(SECRET_VALUE));

    assert_eq!(
        services.stub.reports()[0],
        json!({"state": "running", "health": "healthy", "engine_minor_version": "18.4",
               "pending_restart": ["max_connections"], "certificate_expires_at": VALID_UNTIL})
    );
    // One token for all of it, asked for with the session.
    assert_eq!(services.stub.tokens.load(Ordering::SeqCst), 1);
    let session = &services.stub.requests("PUT /latest/api/token")[0];
    assert!(
        session
            .headers
            .contains("x-origincloud-metadata-token-ttl-seconds: 300")
    );
    let token = &services.stub.requests("GET /latest/meta-data")[0];
    assert!(
        token
            .headers
            .contains("x-origincloud-metadata-token: session-secret")
    );
    for request in services.stub.requests("GET /v1/") {
        assert!(
            request
                .headers
                .contains("authorization: bearer token-secret-1")
        );
    }
    agent.assert_log_holds_no_secret();
}

#[test]
fn reports_at_once_when_the_state_or_the_health_changes_and_when_it_ends() {
    let services = services();
    let timings = Timings {
        interval: Duration::from_secs(3600),
        ..quick()
    };
    let agent = Agent::start(
        &services,
        client(&services, Duration::from_secs(5)),
        timings,
    );
    wait("the first report", || services.stub.reports().len() == 1);

    agent.handle.set_degraded(true);
    wait("the health", || services.stub.reports().len() == 2);
    assert_eq!(services.stub.reports()[1]["health"], "degraded");

    agent.engine.set(RunState::Starting);
    wait("the state", || services.stub.reports().len() == 3);
    assert_eq!(
        services.stub.reports()[2],
        json!({"state": "starting", "health": "unavailable"})
    );

    // Asked to stop, an engine that accepts nothing is stopped.
    agent.stopping.store(true, Ordering::SeqCst);
    wait("the stop", || services.stub.reports().len() == 4);
    assert_eq!(services.stub.reports()[3]["state"], "stopped");
    agent.handle.finish(Duration::from_secs(5));
    assert_eq!(services.stub.reports().len(), 5);
    assert_eq!(services.stub.requests("GET /v1/").len(), 1);
}

#[test]
fn a_refused_report_is_logged_and_not_repeated_unchanged() {
    for (status, code) in [(400, "invalid_report"), (413, "too_large")] {
        let services = services();
        queue_reports(&services, [reply(status, refusal_body(code))]);
        let agent = start(&services);
        wait("three rounds", || {
            services.stub.requests("GET /v1/").len() >= 3
        });
        assert_eq!(services.stub.reports().len(), 1);
        assert!(agent.log().contains(code), "{}", agent.log());
        assert!(agent.log().contains("health is unavailable while"));

        agent.engine.set(RunState::Stopped);
        wait("the changed report", || services.stub.reports().len() >= 2);
        agent.assert_log_holds_no_secret();
    }
}

#[test]
fn an_unauthenticated_request_is_tried_again_with_a_new_token() {
    let services = services();
    queue_desired(&services, [reply(401, refusal_body("unauthenticated"))]);
    let agent = start(&services);
    wait("a report", || !services.stub.reports().is_empty());
    let reads = services.stub.requests("GET /v1/");
    assert!(reads[0].headers.contains("bearer token-secret-1"));
    assert!(reads[1].headers.contains("bearer token-secret-2"));
    assert!(reads[1].at - reads[0].at >= Duration::from_millis(50));
    agent.assert_log_holds_no_secret();
}

#[test]
fn too_many_requests_and_unavailable_wait_as_long_as_they_ask() {
    for (status, code) in [(429, "too_many_requests"), (503, "unavailable")] {
        let services = services();
        let mut refusal = reply(status, refusal_body(code));
        refusal.headers = "Retry-After: 1\r\n";
        queue_desired(&services, [refusal]);
        let agent = start(&services);
        // A change does not cut the wait short.
        wait("the first read", || {
            !services.stub.requests("GET /v1/").is_empty()
        });
        agent.engine.set(RunState::Stopped);
        wait("the second read", || {
            services.stub.requests("GET /v1/").len() >= 2
        });
        let reads = services.stub.requests("GET /v1/");
        assert!(
            reads[1].at - reads[0].at >= Duration::from_secs(1),
            "{status}"
        );
        let reports = services.stub.requests("POST /v1/");
        assert!(reports.iter().all(|r| r.at >= reads[1].at), "{status}");
        agent.assert_log_holds_no_secret();
    }
}

#[test]
fn an_answer_that_cannot_be_read_keeps_the_last_desired_state() {
    let services = services();
    let mut redirect = reply(302, "");
    redirect.headers = "Location: /v1/elsewhere\r\n";
    queue_desired(
        &services,
        [
            reply(200, desired_body()),
            reply(200, "<html>"),
            reply(
                200,
                format!(r#"{{"engine":"postgresql","parameters":"{SECRET_VALUE}"}}"#),
            ),
            reply(
                200,
                r#"{"engine":"postgresql","engine_version":"18","parameters":{"a":null}}"#,
            ),
            reply(500, "oops"),
            redirect,
        ],
    );
    let agent = start(&services);
    let mut seen = 0;
    wait("the first", || agent.handle.newer_than(&mut seen).is_some());
    wait("the bad answers", || {
        services.stub.requests("GET /v1/agent").len() >= 6
    });
    // The stub records a request before the agent has logged its answer.
    wait("the last answer in the log", || agent.log().contains("302"));
    wait("a report after the last", || {
        services.stub.reports().len() >= 6
    });
    let mut again = seen;
    let kept = agent.handle.newer_than(&mut again);
    assert!(kept.is_none_or(|d| d.engine_version == "18"));
    assert!(services.stub.requests("GET /v1/elsewhere").is_empty());
    let log = agent.log();
    assert!(
        log.contains("cannot be read") && log.contains("500") && log.contains("302"),
        "{log}"
    );
    agent.assert_log_holds_no_secret();
}

#[test]
fn another_engines_desired_state_gets_no_report() {
    let services = services();
    let other = r#"{"engine":"mysql","engine_version":"9","parameters":{}}"#;
    queue_desired(&services, std::iter::repeat_n(reply(200, other), 100));
    let _agent = start(&services);
    wait("rounds", || services.stub.requests("GET /v1/").len() >= 3);
    assert!(services.stub.reports().is_empty());
}

#[test]
fn a_slow_endpoint_times_out_and_is_tried_again() {
    let services = services();
    let mut slow = reply(200, desired_body());
    slow.delay = Duration::from_secs(5);
    queue_desired(&services, [slow]);
    let agent = Agent::start(
        &services,
        client(&services, Duration::from_millis(500)),
        quick(),
    );
    wait("a report", || !services.stub.reports().is_empty());
    assert!(agent.log().contains("did not answer"), "{}", agent.log());
}

#[test]
fn an_unreachable_endpoint_is_backed_off_from() {
    let mut services = services();
    // Nothing listens on the port of a listener that is gone.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    services.config.endpoint = format!("https://localhost:{port}");
    let agent = start(&services);
    thread::sleep(Duration::from_millis(1500));
    let lines = agent.log.lock().unwrap().len();
    // Waits of 50 to 400 ms: not one every tick.
    assert!((3..=14).contains(&lines), "{}", agent.log());
    let ended = Instant::now();
    agent.handle.finish(Duration::from_secs(1));
    assert!(ended.elapsed() < Duration::from_secs(2));
    agent.assert_log_holds_no_secret();
}

#[test]
fn a_certificate_of_no_trusted_root_is_refused() {
    let services = services();
    let other = self::services();
    let mut client = Client::with_der_roots(
        &services.config,
        std::slice::from_ref(&other.root),
        Duration::from_secs(5),
    )
    .unwrap();
    assert!(client.desired_state(None).is_err());
    assert!(services.stub.requests("GET /v1/").is_empty());
}

#[test]
fn a_token_near_its_end_is_replaced() {
    let services = services();
    let mut client =
        client(&services, Duration::from_secs(5)).renewing_before(Duration::from_secs(299));
    client.desired_state(None).unwrap();
    client.desired_state(None).unwrap();
    assert_eq!(services.stub.tokens.load(Ordering::SeqCst), 1);
    thread::sleep(Duration::from_millis(1100));
    client.desired_state(None).unwrap();
    assert_eq!(services.stub.tokens.load(Ordering::SeqCst), 2);
}

fn desired_with_admin(version: &str, verifier: Option<&str>) -> Reply {
    let mut admin = json!({"user": "admin", "password_version": version});
    if let Some(verifier) = verifier {
        admin["password_verifier"] = verifier.into();
    }
    reply(
        200,
        json!({"engine": "postgresql", "engine_version": "18", "parameters": {}, "admin": admin})
            .to_string(),
    )
}

#[test]
fn a_password_is_degraded_until_set_and_then_named_in_the_query_and_the_report() {
    let services = services();
    let waiting = desired_with_admin("v-1", Some(VERIFIER));
    queue_desired(&services, std::iter::repeat_n(waiting, 1));
    queue_desired(
        &services,
        std::iter::repeat_n(desired_with_admin("v-1", None), 200),
    );
    let agent = start(&services);
    wait("a degraded report", || {
        services
            .stub
            .reports()
            .iter()
            .any(|r| r["health"] == "degraded")
    });
    assert!(
        services
            .stub
            .reports()
            .iter()
            .all(|r| r.get("admin_password_version").is_none())
    );
    assert_eq!(
        services.stub.requests("GET /v1/")[0].line,
        "GET /v1/agent/desiredState"
    );
    let mut seen = 0;
    let desired = agent.handle.newer_than(&mut seen).unwrap();
    assert!(!format!("{desired:?}").contains(VERIFIER));

    agent.handle.set_admin_password_version("v-1");
    wait("the confirmation", || {
        services
            .stub
            .reports()
            .iter()
            .any(|r| r["admin_password_version"] == "v-1" && r["health"] == "healthy")
    });
    wait("the query", || {
        services
            .stub
            .requests("GET /v1/")
            .iter()
            .any(|r| r.line == "GET /v1/agent/desiredState?admin_password_version=v-1")
    });
    // The verifier is not kept once the password is set.
    let mut seen = 0;
    let desired = agent.handle.newer_than(&mut seen).unwrap();
    assert!(desired.admin.as_ref().unwrap().password_verifier.is_none());

    // A version the agent has not set, and no verifier: the old one is reported.
    queue_desired_first(&services, desired_with_admin("v-2", None));
    wait("degraded again", || {
        services
            .stub
            .reports()
            .last()
            .is_some_and(|r| r["health"] == "degraded" && r["admin_password_version"] == "v-1")
    });
    agent.assert_log_holds_no_secret();
}

/// Answers with `next` from the next read on, for good.
fn queue_desired_first(services: &Services, next: Reply) {
    let mut script = services.stub.script.lock().unwrap();
    script.desired.clear();
    script.desired.extend(std::iter::repeat_n(next, 200));
}

#[test]
fn without_a_valid_certificate_a_running_engine_is_degraded() {
    let services = services();
    let agent = start(&services);
    wait("healthy", || {
        services
            .stub
            .reports()
            .last()
            .is_some_and(|r| r["health"] == "healthy")
    });
    for (certificate, what) in [(None, "none"), (Some("2001-01-01T00:00:00Z"), "expired")] {
        let before = services.stub.reports().len();
        agent.handle.set_certificate(certificate);
        wait(what, || services.stub.reports().len() > before);
        let report = services.stub.reports().pop().unwrap();
        assert_eq!(report["health"], "degraded", "{what}");
        assert_eq!(
            report.get("certificate_expires_at").and_then(Value::as_str),
            certificate,
            "{what}"
        );
    }
    // An engine that accepts nothing serves none.
    agent.engine.set(RunState::Starting);
    wait("the state", || {
        let last = services.stub.reports().pop().unwrap();
        last["state"] == "starting" && last.get("certificate_expires_at").is_none()
    });
}

fn certifier(services: &Services, log: &Arc<Mutex<Vec<String>>>) -> Certifier {
    let sink = log.clone();
    service::spawn_certifier(
        client(services, Duration::from_secs(5)),
        None,
        quick(),
        Box::new(move |m| sink.lock().unwrap().push(m.to_owned())),
    )
}

fn taken(certifier: &Certifier) -> Certificate {
    let mut got = None;
    wait("a certificate", || {
        got = certifier.take();
        got.is_some()
    });
    got.unwrap()
}

fn signing_requests(services: &Services) -> Vec<String> {
    services
        .stub
        .requests("POST /v1/agent/certificates")
        .iter()
        .map(|r| {
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            assert_eq!(body.as_object().unwrap().len(), 1);
            body["certificate_signing_request"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[test]
fn a_certificate_is_asked_for_at_once_and_again_from_renew_after_on_with_a_new_key() {
    let services = services();
    services.stub.script.lock().unwrap().renew_after = Some("2001-01-01T00:00:00Z");
    let log = Arc::default();
    let asked = SystemTime::now();
    let certifier = certifier(&services, &log);
    let first = taken(&certifier);
    assert_eq!(first.expires_at(), VALID_UNTIL);
    // Not asked for again while the first is being put in place.
    thread::sleep(Duration::from_millis(600));
    assert_eq!(signing_requests(&services).len(), 1);

    // However far back the service's renew_after lies.
    assert!(first.renew_after() >= asked + Duration::from_secs(240));
    certifier.accepted(SystemTime::now());
    let second = taken(&certifier);
    assert_ne!(first.leaf(), second.leaf());
    let requests = signing_requests(&services);
    assert_eq!(requests.len(), 2);
    assert_ne!(requests[0], requests[1]);
    // The key stays here.
    assert!(requests.iter().all(|r| !r.contains("PRIVATE")));

    // Before renew_after, none is asked for.
    certifier.accepted(Certificate::renew_after(&second) + Duration::from_secs(u32::MAX.into()));
    thread::sleep(Duration::from_millis(900));
    assert_eq!(signing_requests(&services).len(), 2);

    // One that does not work is replaced.
    certifier.rejected();
    taken(&certifier);
    assert_eq!(log.lock().unwrap().len(), 0);
}

#[test]
fn a_certificate_that_cannot_be_had_is_tried_again_and_logged_once() {
    let services = services();
    let other = Authority::default();
    let not_for_the_key = other.answer_for_another_key(VALID_UNTIL);
    {
        let mut script = services.stub.script.lock().unwrap();
        // A service that does not serve certificates yet.
        script
            .certificates
            .extend(std::iter::repeat_n(reply(404, ""), 3));
        script
            .certificates
            .push_back(reply(400, refusal_body("invalid_request")));
        script.certificates.push_back(reply(200, "<html>"));
        script.certificates.push_back(reply(200, not_for_the_key));
        let mut limited = reply(429, refusal_body("too_many_certificates"));
        limited.headers = "Retry-After: 1\r\n";
        script.certificates.push_back(limited);
    }
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let certifier = certifier(&services, &log);
    taken(&certifier);

    let requests = services.stub.requests("POST /v1/agent/certificates");
    assert_eq!(requests.len(), 8);
    assert!(requests[7].at - requests[6].at >= Duration::from_secs(1));
    let log = log.lock().unwrap().join("\n");
    assert_eq!(log.matches("404").count(), 1, "{log}");
    for said in [
        "400 invalid_request",
        "cannot be read",
        "not for its key",
        "429",
    ] {
        let said = if said == "429" {
            "too many requests"
        } else {
            said
        };
        assert!(log.contains(said), "{said}: {log}");
    }
    assert!(!log.contains("secret") && !log.contains("PRIVATE"), "{log}");
}

#[test]
fn the_expiry_is_the_certificates_and_not_the_services() {
    let services = services();
    let signed = Authority::default();
    let request = origin_database_agent::certificate::Request::generate().unwrap();
    let not_after = parse_utc(VALID_UNTIL).unwrap();
    let chain = signed.sign(&request.request, not_after);
    // As the certifier takes the service's answer, whose `expires_at` differs.
    let answer = answer_with(&chain, VALID_UNTIL, "2001-01-01T00:00:00Z");
    services
        .stub
        .script
        .lock()
        .unwrap()
        .certificates
        .push_back(reply(200, answer));
    let issued = client(&services, Duration::from_secs(5))
        .certificate(&request.request)
        .unwrap();
    let certificate = Certificate::issued(
        &request.key,
        &issued.certificate_chain,
        &issued.renew_after,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(certificate.expires_at(), VALID_UNTIL);
}

#[test]
fn a_stored_certificate_near_its_expiry_is_renewed_at_once() {
    let services = services();
    let request = origin_database_agent::certificate::Request::generate().unwrap();
    let chain = Authority::default().sign(
        &request.request,
        SystemTime::now() + Duration::from_secs(3600),
    );
    let stored = Certificate::new(&request.key, &chain, VALID_UNTIL).unwrap();
    let certifier = service::spawn_certifier(
        client(&services, Duration::from_secs(5)),
        Some(stored.renew_after()),
        quick(),
        Box::new(|_| {}),
    );
    assert_ne!(taken(&certifier).leaf(), stored.leaf());
}

/// A server that speaks as much of PostgreSQL's protocol as a probe.
fn postgres(answer: u8, config: Option<Arc<rustls::ServerConfig>>) -> std::net::SocketAddr {
    let port = listen(move |mut stream| {
        let mut request = [0; 8];
        stream.read_exact(&mut request).unwrap();
        assert_eq!(request, [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]);
        stream.write_all(&[answer]).unwrap();
        if let Some(config) = &config {
            let connection = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut tls = rustls::StreamOwned::new(connection, stream);
            let _ = tls.read_to_end(&mut Vec::new());
        }
    });
    std::net::SocketAddr::from(([127, 0, 0, 1], port))
}

#[test]
fn a_probe_tells_which_certificate_is_served() {
    let signed = rcgen::generate_simple_self_signed(vec!["db.example".into()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signed.signing_key.serialize_der()));
    let config =
        rustls::ServerConfig::builder_with_provider(Arc::new(rustls_graviola::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![signed.cert.der().clone()], key)
            .unwrap();
    let ask = |address| probe(address, Duration::from_secs(5));
    assert_eq!(
        ask(postgres(b'S', Some(Arc::new(config)))),
        Served::Certificate(signed.cert.der().to_vec())
    );
    assert_eq!(ask(postgres(b'N', None)), Served::NoTls);
    assert_eq!(ask(postgres(b'E', None)), Served::Unknown);
    let gone = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    assert_eq!(ask(gone), Served::Unknown);
}

/// A running engine with something measured, each time it was asked for.
struct Measured {
    engine: Engine,
    asked: u64,
    version: Option<String>,
}

impl Source for Measured {
    fn state(&mut self) -> RunState {
        self.engine.state()
    }
    fn details(&mut self) -> Details {
        let mut details = self.engine.details();
        if let Some(version) = &self.version {
            details.version = Some(version.clone());
        }
        details
    }
    fn request_measurements(&mut self) {
        self.asked += 1;
    }
    fn take_measurements(&mut self) -> Option<Measurements> {
        (std::mem::take(&mut self.asked) > 0).then(|| Measurements {
            run: "c2a7e0b4-6d15-4f0a-8a3e-71f9d2b85c36".into(),
            counters: [(Counter::Transactions, 5), (Counter::CpuMilliseconds, 7)].into(),
            levels: [(Level::OpenConnections, 2)].into(),
        })
    }
}

fn measured(services: &Services, engine: &Engine, version: Option<String>) -> Handle {
    let handle = service::spawn(
        client(services, Duration::from_secs(5)),
        Box::new(Measured {
            engine: engine.clone(),
            asked: 0,
            version,
        }),
        ("postgresql".into(), 18),
        Arc::default(),
        quick(),
        Box::new(|_| {}),
    );
    handle.set_certificate(Some(VALID_UNTIL));
    handle
}

#[test]
fn a_report_holds_what_was_measured_and_of_a_stopped_engine_the_nodes_alone() {
    let services = services();
    let engine = Engine::running();
    let handle = measured(&services, &engine, None);
    let with = |state: &str| {
        services
            .stub
            .reports()
            .into_iter()
            .find(|r| r["state"] == state && r.get("measurements").is_some())
    };
    wait("measurements", || with("running").is_some());
    assert_eq!(
        with("running").unwrap()["measurements"],
        json!({"run": "c2a7e0b4-6d15-4f0a-8a3e-71f9d2b85c36",
               "counters": {"transactions": 5, "cpu_milliseconds": 7},
               "levels": {"open_connections": 2}})
    );
    engine.set(RunState::Starting);
    wait("measurements of the node", || with("starting").is_some());
    assert_eq!(
        with("starting").unwrap()["measurements"],
        json!({"run": "c2a7e0b4-6d15-4f0a-8a3e-71f9d2b85c36",
               "counters": {"cpu_milliseconds": 7}})
    );
    handle.finish(Duration::from_secs(5));
}

#[test]
fn a_report_that_measurements_would_make_too_large_is_sent_without_them() {
    let services = services();
    // A version that leaves room for the rest of a report, and not for measurements.
    let version = format!("18.{}", "1".repeat(16_150));
    let handle = measured(&services, &Engine::running(), Some(version.clone()));
    wait("reports", || services.stub.reports().len() >= 3);
    for request in services.stub.requests("POST /v1/agent/reports") {
        assert!(request.body.len() <= 16 * 1024);
    }
    for report in services.stub.reports() {
        assert_eq!(report["engine_minor_version"], version.as_str());
        assert_eq!(report.get("measurements"), None);
    }
    handle.finish(Duration::from_secs(5));
}
