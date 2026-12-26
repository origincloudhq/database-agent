//! The agent's client against a stub of the service's contract, over TLS, and
//! of the metadata service. No engine is needed.

use origin_database_agent::config::ServiceConfig;
use origin_database_agent::engine::RunState;
use origin_database_agent::service::{self, Client, Details, Handle, Source, Timings};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SECRET_VALUE: &str = "value-that-stays-secret";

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
}

#[derive(Default)]
struct Stub {
    script: Mutex<Script>,
    requests: Mutex<Vec<Request>>,
    tokens: AtomicU32,
}

impl Stub {
    fn answer(&self, request: &Request) -> Reply {
        let mut script = self.script.lock().unwrap();
        match request.line.as_str() {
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
               "pending_restart": ["max_connections"]})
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
    assert!(client.desired_state().is_err());
    assert!(services.stub.requests("GET /v1/").is_empty());
}

#[test]
fn a_token_near_its_end_is_replaced() {
    let services = services();
    let mut client =
        client(&services, Duration::from_secs(5)).renewing_before(Duration::from_secs(299));
    client.desired_state().unwrap();
    client.desired_state().unwrap();
    assert_eq!(services.stub.tokens.load(Ordering::SeqCst), 1);
    thread::sleep(Duration::from_millis(1100));
    client.desired_state().unwrap();
    assert_eq!(services.stub.tokens.load(Ordering::SeqCst), 2);
}
