//! `afkd cloud`: joins this machine to an organization on afkd's server, leaves it, or says
//! which it is in. A join goes through RFC 8628's device flow, a link a person opens to pick the
//! organization, or through an organization's join key, with no browser; either way it ends
//! with the machine's credential, kept in afkd's credential file ([`afkd_wire::cloud`]).
//!
//! Three layers, each tested on its own: the protocol ([`Api`] and the answer parsers, pure
//! over a status and a body), the device flow's poll as a pure step ([`next_poll`]) inside a
//! loop that sleeps through an injected sleep, and the verbs, which print and are driven by
//! `e2e_cloud.rs` against a loopback server.
//!
//! A join and a leave also switch a running daemon, with the wire verbs it already takes: a
//! reload alone neither stops a service the new config leaves out nor starts one it adds. A
//! join stops each live service, letting a run in flight finish, then reloads, which reads the
//! credential file, drops them all and opens the daemon's link to the server, over which it is
//! sent its configuration. A leave reloads the files, then arms the services that start
//! with the daemon, as `afkd --install` does.

use std::fmt::{self, Write as _};
use std::path::Path;
use std::thread;
use std::time::Duration;

use afkd_engine::host::Host as _;
use afkd_lang::instance_base;
use afkd_system::wallclock::utc_minute;
use afkd_system::SystemHost;
use afkd_wire::cloud::{self, CloudStatus, LinkState, Membership};
use afkd_wire::paths::{
    default_config_path, running_instance_pid, socket_path, status_file_path,
    DefaultConfigPathError,
};
use afkd_wire::proto::ServiceState;
use afkd_wire::verb::ControlVerb;
use afkd_wire::Outcome;
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::control::{family_reports, Report};
use crate::dial;
use crate::fileinstall::arm_services;
use crate::reloadclient::request_reload;
use crate::stdout;
use crate::top::Target;
use afkd_wire::verb::reads_stopped;

/// afkd's server, where organizations keep their machines.
const CLOUD_URL: &str = "https://app.afkd.sh";

/// How long one request may take, from the connect to the answer's last byte.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How much longer each poll waits once the server answers `slow_down`, as RFC 8628 asks.
const SLOW_DOWN: Duration = Duration::from_secs(5);

/// The grant type of RFC 8628's token request.
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// Asks for a device code for the machine named in the form.
const DEVICE_CODE: Endpoint = Endpoint {
    method: "POST",
    path: "/api/device/code",
};

/// Polls with the device code until a person approves it.
const DEVICE_TOKEN: Endpoint = Endpoint {
    method: "POST",
    path: "/api/device/token",
};

/// Joins with a join key.
const MACHINES: Endpoint = Endpoint {
    method: "POST",
    path: "/api/machines",
};

/// Asks who the machine is and which configurations it is in.
const MACHINE: Endpoint = Endpoint {
    method: "GET",
    path: "/api/machine",
};

/// Leaves the organization.
const LEAVE: Endpoint = Endpoint {
    method: "DELETE",
    path: "/api/machine",
};

/// The poll failure for a code that ran out of time.
const EXPIRED: &str = "the code expired before it was used; run afkd cloud join again";

/// What `afkd cloud` was asked to do.
#[derive(Clone, PartialEq, Eq)]
pub enum CloudAction {
    /// Says which organization the machine is in, or that it runs its own files.
    Show,
    /// Joins an organization: with a join key, or by a link a person opens when it is `None`.
    Join {
        /// The organization's join key, `afk_join_…`.
        key: Option<String>,
    },
    /// Leaves the organization and deletes the credential.
    Leave,
}

// A join key lets any machine join its organization.
impl fmt::Debug for CloudAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Show => f.write_str("Show"),
            Self::Join { key } => f
                .debug_struct("Join")
                .field("with_key", &key.is_some())
                .finish_non_exhaustive(),
            Self::Leave => f.write_str("Leave"),
        }
    }
}

/// The services of this machine's own files, split as the daemon's boot splits them: the ones
/// that start with it, and the `autostart false` ones that stay stopped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileServices {
    /// The services a leave arms, by name.
    pub arm: Vec<String>,
    /// The services that stay stopped, by name.
    pub parked: Vec<String>,
}

/// One request of the server's API, named by its method and path in a fault.
#[derive(Debug, Clone, Copy)]
struct Endpoint {
    method: &'static str,
    path: &'static str,
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.method, self.path)
    }
}

/// What the server answered one request.
#[derive(Debug)]
struct Answer {
    status: u16,
    body: String,
}

impl Answer {
    /// Whether the status says the request did what it asked.
    fn succeeded(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Why a request did not do what it asked.
#[derive(Debug, PartialEq, Eq)]
enum Fault {
    /// No answer came, for the transport's reason.
    Unreachable(String),
    /// The server refused the machine's credential: the machine was removed, or the key it
    /// joined with was revoked.
    Refused,
    /// The server said no, in its own sentence, or answered what afkd cannot read.
    Said(String),
}

impl Fault {
    /// The fault as a sentence about `server`.
    fn message(self, server: &str) -> String {
        match self {
            Self::Unreachable(reason) => format!("cannot reach {server}: {reason}"),
            Self::Refused => format!(
                "{server} refused this machine's credential: it was removed, or the key it \
                 joined with was revoked"
            ),
            Self::Said(sentence) => sentence,
        }
    }
}

/// The body of every answer that refuses or fails: why, in a sentence, or RFC 8628's code
/// from the token request.
#[derive(Deserialize)]
struct Problem {
    error: String,
}

/// RFC 8628's device authorization response.
#[derive(Deserialize)]
struct DeviceAuthorization {
    device_code: String,
    user_code: String,
    verification_uri_complete: String,
    expires_in: u64,
    interval: u64,
}

// The device code redeems the machine's credential once a person approves it.
impl fmt::Debug for DeviceAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceAuthorization")
            .field("user_code", &self.user_code)
            .field("verification_uri_complete", &self.verification_uri_complete)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

/// An approved code's answer to the token request: the machine's credential as RFC 8628's
/// access token.
#[derive(Deserialize)]
struct Granted {
    access_token: String,
    organization: String,
    machine: String,
}

/// What either join ends with: the machine's credential, its organization and its name.
#[derive(Clone, PartialEq, Eq, Deserialize)]
struct Joined {
    credential: String,
    organization: String,
    machine: String,
}

// The credential is the machine's whole authority on the server.
impl fmt::Debug for Joined {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Joined")
            .field("organization", &self.organization)
            .field("machine", &self.machine)
            .finish_non_exhaustive()
    }
}

/// The token request's answer: the credential, or RFC 8628's error code.
#[derive(Debug, PartialEq, Eq)]
enum TokenAnswer {
    Granted(Joined),
    Error(String),
}

/// Who the machine is, as the server knows it.
#[derive(Debug, PartialEq, Eq, Deserialize)]
struct Identity {
    organization: String,
    machine: String,
    /// The configurations it is in, by name.
    configurations: Vec<String>,
}

/// What the device flow does after one token answer.
#[derive(Debug, PartialEq, Eq)]
enum Poll {
    /// Asks again after this long.
    Wait(Duration),
    /// The code was approved.
    Joined(Joined),
    /// The code will never be approved, for this reason.
    Fail(String),
}

/// The server afkd talks to, and the agent its requests go out through.
struct Api {
    base: String,
    agent: ureq::Agent,
}

impl Api {
    /// A client of the server at `base`, through the proxy the environment names.
    fn new(base: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(ureq::Proxy::try_from_env())
            .timeout_global(Some(REQUEST_TIMEOUT))
            .user_agent(format!("afkd/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent();
        Self {
            base: base.to_owned(),
            agent,
        }
    }

    /// The URL of `endpoint` on this server.
    fn url(&self, endpoint: Endpoint) -> String {
        format!("{}{}", self.base, endpoint.path)
    }

    /// Asks for a device code for the machine `name`.
    fn device_code(&self, name: &str) -> Result<DeviceAuthorization, Fault> {
        let response = self
            .agent
            .post(self.url(DEVICE_CODE))
            .send_form([("name", name)]);
        parse_device_code(&answered(response)?)
    }

    /// Asks whether the code `device_code` was approved.
    fn device_token(&self, device_code: &str) -> Result<TokenAnswer, Fault> {
        let response = self
            .agent
            .post(self.url(DEVICE_TOKEN))
            .send_form([("grant_type", DEVICE_GRANT), ("device_code", device_code)]);
        parse_token(&answered(response)?)
    }

    /// Joins the machine `name` with the join key `key`.
    fn join_with_key(&self, key: &str, name: &str) -> Result<Joined, Fault> {
        let response = self
            .agent
            .post(self.url(MACHINES))
            .header("Authorization", format!("Bearer {key}"))
            .send_form([("name", name)]);
        parse_key_join(&answered(response)?)
    }

    /// Asks who the machine with `credential` is.
    fn machine(&self, credential: &str) -> Result<Identity, Fault> {
        let response = self
            .agent
            .get(self.url(MACHINE))
            .header("Authorization", format!("Bearer {credential}"))
            .call();
        parse_identity(&answered(response)?)
    }

    /// Takes the machine with `credential` out of its organization.
    fn leave(&self, credential: &str) -> Result<(), Fault> {
        let response = self
            .agent
            .delete(self.url(LEAVE))
            .header("Authorization", format!("Bearer {credential}"))
            .call();
        parse_left(&answered(response)?)
    }
}

/// Reads a response's status and body, or why none came.
fn answered(
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<Answer, Fault> {
    let mut response = response.map_err(|err| Fault::Unreachable(err.to_string()))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|err| Fault::Unreachable(err.to_string()))?;
    Ok(Answer { status, body })
}

/// The answer's body as a `T`, or why `endpoint`'s answer is not one.
fn body<T: DeserializeOwned>(endpoint: Endpoint, answer: &Answer) -> Result<T, Fault> {
    serde_json::from_str(&answer.body).map_err(|err| {
        Fault::Said(format!(
            "{endpoint} answered {} with a body afkd cannot read: {err}",
            answer.status
        ))
    })
}

/// What `endpoint`'s answer says when it did not do what it asked: the server's sentence, or
/// the status when it gave none.
fn refusal(endpoint: Endpoint, answer: &Answer) -> Fault {
    match serde_json::from_str::<Problem>(&answer.body) {
        Ok(problem) => Fault::Said(problem.error),
        Err(_) => Fault::Said(format!(
            "{endpoint} answered {} with no reason",
            answer.status
        )),
    }
}

/// The answer to [`DEVICE_CODE`].
fn parse_device_code(answer: &Answer) -> Result<DeviceAuthorization, Fault> {
    if answer.succeeded() {
        body(DEVICE_CODE, answer)
    } else {
        Err(refusal(DEVICE_CODE, answer))
    }
}

/// The answer to [`DEVICE_TOKEN`]: a `400` carries RFC 8628's code, not a sentence.
fn parse_token(answer: &Answer) -> Result<TokenAnswer, Fault> {
    if answer.succeeded() {
        let granted: Granted = body(DEVICE_TOKEN, answer)?;
        return Ok(TokenAnswer::Granted(Joined {
            credential: granted.access_token,
            organization: granted.organization,
            machine: granted.machine,
        }));
    }
    match (answer.status, serde_json::from_str::<Problem>(&answer.body)) {
        (400, Ok(problem)) => Ok(TokenAnswer::Error(problem.error)),
        _ => Err(refusal(DEVICE_TOKEN, answer)),
    }
}

/// The answer to [`MACHINES`].
fn parse_key_join(answer: &Answer) -> Result<Joined, Fault> {
    if answer.succeeded() {
        body(MACHINES, answer)
    } else {
        Err(refusal(MACHINES, answer))
    }
}

/// The answer to [`MACHINE`]: a `401` is a machine the server no longer has.
fn parse_identity(answer: &Answer) -> Result<Identity, Fault> {
    match answer.status {
        _ if answer.succeeded() => body(MACHINE, answer),
        401 => Err(Fault::Refused),
        _ => Err(refusal(MACHINE, answer)),
    }
}

/// The answer to [`LEAVE`]: a `401` is a machine the server no longer has.
fn parse_left(answer: &Answer) -> Result<(), Fault> {
    match answer.status {
        _ if answer.succeeded() => Ok(()),
        401 => Err(Fault::Refused),
        _ => Err(refusal(LEAVE, answer)),
    }
}

/// What the device flow does after `answer`, polling every `interval` with `left` until the
/// code expires: RFC 8628's codes, `slow_down` lengthening the wait by [`SLOW_DOWN`], and a
/// wait past the code's life ending the poll.
fn next_poll(answer: TokenAnswer, interval: Duration, left: Duration) -> Poll {
    let code = match answer {
        TokenAnswer::Granted(joined) => return Poll::Joined(joined),
        TokenAnswer::Error(code) => code,
    };
    let wait = match code.as_str() {
        "authorization_pending" => interval,
        "slow_down" => interval + SLOW_DOWN,
        "expired_token" => return Poll::Fail(EXPIRED.to_owned()),
        "access_denied" => {
            return Poll::Fail(
                "the join was declined on the page; run afkd cloud join again".to_owned(),
            )
        }
        "invalid_grant" => {
            return Poll::Fail(
                "the server knows no such code, or it was used already; run afkd cloud join \
                 again"
                    .to_owned(),
            )
        }
        other => return Poll::Fail(format!("the server refused the code: {other}")),
    };
    if wait > left {
        Poll::Fail(EXPIRED.to_owned())
    } else {
        Poll::Wait(wait)
    }
}

/// Asks `ask` for the token until the code is approved, refused or expires, sleeping through
/// `sleep` between asks. The first ask goes out at once; each wait after it is the last one
/// [`next_poll`] gave, so a `slow_down` lengthens every wait after it.
fn poll_token(
    ask: &mut dyn FnMut() -> Result<TokenAnswer, String>,
    code: &DeviceAuthorization,
    sleep: &dyn Fn(Duration),
) -> Result<Joined, String> {
    let mut interval = Duration::from_secs(code.interval.max(1));
    let mut left = Duration::from_secs(code.expires_in);
    loop {
        match next_poll(ask()?, interval, left) {
            Poll::Wait(wait) => {
                interval = wait;
                left = left.saturating_sub(wait);
                sleep(wait);
            }
            Poll::Joined(joined) => return Ok(joined),
            Poll::Fail(reason) => return Err(reason),
        }
    }
}

/// [`CLOUD_URL`], or the test-only override [`cloud::CLOUD_URL_ENV`] when one is set, without a
/// trailing `/`.
///
/// # Errors
///
/// Returns the refusal, as a sentence, when the override is neither an `https://` nor an
/// `http://` address.
fn server_url() -> Result<String, String> {
    server_url_from(std::env::var(cloud::CLOUD_URL_ENV).ok())
}

/// [`server_url`] for the override's `value`: unset or empty is [`CLOUD_URL`]. The scheme is
/// matched case-sensitively, as [`cloud::link_url`] matches it, so a join never stores a server
/// the daemon cannot link to.
///
/// # Errors
///
/// Returns the refusal, as a sentence, when `value` starts with neither `https://` nor
/// `http://`.
fn server_url_from(value: Option<String>) -> Result<String, String> {
    let url = value
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| CLOUD_URL.to_owned());
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(format!(
            "{} is {url}: afkd's server is an https:// or http:// address",
            cloud::CLOUD_URL_ENV
        ));
    }
    Ok(url.trim_end_matches('/').to_owned())
}

/// Prints the warning for a plain `http://` `server` on stderr, once, before anything is sent
/// to it.
fn warn_plain(server: &str) {
    if let Some(warning) = cloud::plain_http_warning(server) {
        eprintln!("{warning}");
    }
}

/// Labelled rows, their values aligned one column past the widest label.
fn rows(rows: &[(&str, &str)]) -> String {
    let width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (label, value) in rows {
        let _ = writeln!(out, "{label:<width$}  {value}");
    }
    out
}

/// What `afkd cloud` prints for a machine the server answered for, `daemon` its daemon's row.
fn show_block(identity: &Identity, server: &str, daemon: &str) -> String {
    let configurations = if identity.configurations.is_empty() {
        "none: it runs nothing until it is put in one".to_owned()
    } else {
        identity.configurations.join(", ")
    };
    rows(&[
        ("Organization", identity.organization.as_str()),
        ("Machine", identity.machine.as_str()),
        ("Configurations", configurations.as_str()),
        ("Server", server),
        ("Daemon", daemon),
    ])
}

/// The `Daemon` row: whether a daemon runs, and, joined, how its link stands and what it runs,
/// each configuration named with the count of its live machines, from `status.json`'s `cloud`
/// block, or that `organization` is not paid for, or that `machine` is in none of its pools,
/// then the plugins it installs for a configuration and why the configuration it was sent does
/// not run. A running daemon with no block runs this machine's own files, since it has not
/// reloaded since the join.
fn daemon_row(
    running: bool,
    cloud: Option<&CloudStatus>,
    organization: &str,
    machine: &str,
) -> String {
    if !running {
        return "not running".to_owned();
    }
    let Some(cloud) = cloud else {
        return "runs this machine's own files: afkd reload links it".to_owned();
    };
    let server = &cloud.server;
    let mut installing = cloud.installing.as_ref();
    let runs = (!cloud.configurations.is_empty()).then(|| {
        cloud
            .configurations
            .iter()
            .map(|name| match cloud.live_machines.get(name) {
                Some(1) => format!("{name}  1 machine live"),
                Some(live) => format!("{name}  {live} machines live"),
                None => name.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    });
    let mut row = match (cloud.link, runs.as_deref(), cloud.assigned) {
        (LinkState::Connecting, ..) => format!("connecting to {server}"),
        (LinkState::Connected, _, false) => {
            format!("linked to {server}: no configuration sent yet")
        }
        (LinkState::Connected, Some(configuration), true) => format!("runs {configuration}"),
        (LinkState::Connected, None, true) if cloud.unpaid => {
            format!("{organization} is not paid for: it runs nothing until an owner pays for it")
        }
        (LinkState::Connected, None, true) if cloud.unpooled => format!(
            "{machine} is in no pool of {organization}: it runs nothing until it is added to one on {server}"
        ),
        (LinkState::Connected, None, true) => match (installing.take(), &cloud.fault) {
            (Some(install), _) => format!(
                "in {}, installing {} first: it runs nothing yet",
                install.configuration,
                install.plugins.join(", ")
            ),
            (None, Some(_)) => "runs nothing".to_owned(),
            (None, None) => "in no configuration: it runs nothing".to_owned(),
        },
        (LinkState::Waiting, configuration, _) => {
            let why = cloud
                .reason
                .as_deref()
                .map_or_else(String::new, |reason| format!(" ({reason})"));
            let runs = configuration.map_or_else(
                || "it runs nothing".to_owned(),
                |configuration| format!("it still runs {configuration}"),
            );
            format!("waiting for {server}{why}: {runs}")
        }
        (LinkState::Refused, ..) => format!("refused by {server}: it runs nothing"),
    };
    if let Some(install) = installing {
        let _ = write!(
            row,
            "; installing {} for {}",
            install.plugins.join(", "),
            install.configuration
        );
    }
    if let Some(fault) = &cloud.fault {
        let _ = write!(row, "; {fault}");
    }
    row
}

/// What is wrong on the machine, as a joined daemon's `cloud` block lists it, newest first, after a
/// blank line and a heading: each problem's minute in UTC and its title, and under it each of its
/// lines. Nothing when it lists none.
fn problems_block(cloud: Option<&CloudStatus>) -> String {
    let Some(problems) = cloud.map(|cloud| &cloud.problems).filter(|p| !p.is_empty()) else {
        return String::new();
    };
    let mut out = "\nProblems, newest first:\n".to_owned();
    for problem in problems {
        let _ = writeln!(out, "  {}  {}", utc_minute(problem.at_ms), problem.what);
        for line in &problem.lines {
            let _ = writeln!(out, "    {line}");
        }
    }
    out
}

/// Whether a daemon runs on this machine, and the `cloud` block of its status file. A file
/// that cannot be read, or whose block does not parse, reads as no block.
fn daemon_now() -> (bool, Option<CloudStatus>) {
    if running_instance_pid().is_none() {
        return (false, None);
    }
    let cloud = status_file_path()
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|mut status| {
            let block = status.get_mut("cloud")?.take();
            serde_json::from_value(block).ok()
        });
    (true, cloud)
}

/// Joins this machine to an organization, leaves it, or says which it is in, and switches a
/// running daemon to match. Prints its verdict, on stdout when it did what it was asked (exit
/// 0) and on stderr when not (exit 1). `file_services` reads which services of this machine's
/// own files start with the daemon, asked only once a leave's reload is applied. Talks to a
/// server and a daemon, so `e2e_cloud.rs` covers this body.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError`] when the state directory that holds the credential file
/// and the daemon's socket, or the config directory a machine of its own runs from, cannot be
/// named.
pub fn run_cloud(
    action: CloudAction,
    file_services: &dyn Fn() -> Result<FileServices, String>,
) -> Result<Outcome, DefaultConfigPathError> {
    let path = cloud::file_path()?;
    match action {
        CloudAction::Show => show(&path),
        CloudAction::Join { key } => join(&path, key.as_deref()),
        CloudAction::Leave => leave(&path, file_services),
    }
}

/// `afkd cloud`: the organization, the machine and its configurations, as the server answers
/// for the credential at `path`, and what its daemon runs.
fn show(path: &Path) -> Result<Outcome, DefaultConfigPathError> {
    const VERB: &str = "afkd cloud";
    let membership = match cloud::read_at(path) {
        Ok(Some(membership)) => membership,
        Ok(None) => {
            stdout::line(format_args!(
                "This machine is in no organization: afkd runs its own files, {}",
                default_config_path()?.display()
            ));
            return Ok(Outcome::Success);
        }
        Err(err) => return Ok(refuse(VERB, &err.to_string())),
    };
    let Membership {
        server,
        organization,
        machine,
        credential,
    } = &membership;
    let (running, block) = daemon_now();
    let daemon = daemon_row(running, block.as_ref(), organization, machine);
    let problems = problems_block(block.as_ref());
    warn_plain(server);
    Ok(match Api::new(server).machine(credential) {
        Ok(identity) => {
            stdout::text(format_args!(
                "{}{problems}",
                show_block(&identity, server, &daemon)
            ));
            Outcome::Success
        }
        Err(Fault::Refused) => refuse(
            VERB,
            &format!(
                "{machine} was removed from {organization} on {server}, or the key it joined \
                 with was revoked: it runs nothing. afkd cloud leave goes back to this \
                 machine's own files."
            ),
        ),
        Err(fault) => {
            stdout::text(format_args!(
                "{}{problems}",
                rows(&[
                    ("Organization", organization.as_str()),
                    ("Machine", machine.as_str()),
                    ("Daemon", daemon.as_str()),
                ])
            ));
            refuse(VERB, &fault.message(server))
        }
    })
}

/// `afkd cloud join`: joins with `key`, or by the device flow without one, and writes the
/// credential to `path`. Refused, with nothing sent, while the machine is in an organization.
fn join(path: &Path, key: Option<&str>) -> Result<Outcome, DefaultConfigPathError> {
    const VERB: &str = "afkd cloud join";
    match cloud::read_at(path) {
        Ok(None) => {}
        Ok(Some(membership)) => {
            return Ok(refuse(
                VERB,
                &format!(
                    "this machine is in {} already; leave it first: afkd cloud leave",
                    membership.organization
                ),
            ))
        }
        Err(err) => return Ok(refuse(VERB, &format!("{err}; afkd cloud leave removes it"))),
    }
    let hostname = SystemHost.hostname();
    let name = hostname.trim();
    if name.is_empty() {
        return Ok(refuse(VERB, "this machine has no hostname to be named by"));
    }
    let server = match server_url() {
        Ok(server) => server,
        Err(reason) => return Ok(refuse(VERB, &reason)),
    };
    warn_plain(&server);
    let api = Api::new(&server);
    let joined = match key {
        Some(key) => api
            .join_with_key(key, name)
            .map_err(|fault| fault.message(&server)),
        None => join_by_link(&api, name, &server),
    };
    let joined = match joined {
        Ok(joined) => joined,
        Err(reason) => return Ok(refuse(VERB, &reason)),
    };
    let membership = Membership {
        server,
        organization: joined.organization,
        machine: joined.machine,
        credential: joined.credential,
    };
    if let Err(err) = cloud::write_at(path, &membership) {
        return Ok(refuse(
            VERB,
            &format!(
                "{} joined {}, but its credential could not be written to {}: {err}; remove \
                 it on the organization's page and join again",
                membership.machine,
                membership.organization,
                path.display()
            ),
        ));
    }
    stdout::line(format_args!(
        "{} joined {}. It runs nothing until it is put in a configuration.",
        membership.machine, membership.organization
    ));
    stop_running_daemon()
}

/// Switches a running daemon off this machine's files once the credential file is written:
/// stops each live service, then reloads, which reads the file and drops every stopped one. A
/// run in flight is let finish, as `afkd stop` lets it. A stop that fails still reloads: the
/// service, still draining, starts no new run. The file stays either way, since the next start
/// honours it.
fn stop_running_daemon() -> Result<Outcome, DefaultConfigPathError> {
    const VERB: &str = "afkd cloud join";
    if running_instance_pid().is_none() {
        stdout::line("no afkd daemon is running: it runs nothing when it starts");
        return Ok(Outcome::Success);
    }
    let mut target = Target::Uds(socket_path()?);
    // Reads the whole service list, so it attaches in full.
    let live = match dial::dial_attached(&mut target) {
        Ok(attached) => live_families(&attached.services),
        Err(message) => {
            return Ok(refuse(
                VERB,
                &format!(
                    "{message}; the running daemon still runs this machine's files: restart it"
                ),
            ))
        }
    };
    let mut outcome = Outcome::Success;
    for name in &live {
        if print_reports(&family_reports(ControlVerb::Stop, name, &mut target)) == Outcome::Failure
        {
            outcome = Outcome::Failure;
        }
    }
    match request_reload(&mut target) {
        Ok(report) if report.ok => stdout::line(&report.line),
        Ok(report) => {
            outcome = refuse(
                VERB,
                &format!(
                    "the running daemon did not reload: {}; restart it",
                    report.line
                ),
            );
        }
        Err(message) => {
            outcome = refuse(
                VERB,
                &format!("the running daemon did not reload: {message}; restart it"),
            );
        }
    }
    Ok(outcome)
}

/// Switches a running daemon back to this machine's files once the credential file is gone:
/// reloads, which reads them and adds every service, starting the ones that start with the
/// daemon, then reports the arm of each one `file_services` says starts with it.
fn arm_running_daemon(
    file_services: &dyn Fn() -> Result<FileServices, String>,
) -> Result<Outcome, DefaultConfigPathError> {
    const VERB: &str = "afkd cloud leave";
    if running_instance_pid().is_none() {
        stdout::line("no afkd daemon is running: its services start with it");
        return Ok(Outcome::Success);
    }
    let mut target = Target::Uds(socket_path()?);
    let refused = match request_reload(&mut target) {
        Ok(report) if report.ok => {
            stdout::line(&report.line);
            None
        }
        Ok(report) => Some(report.line),
        Err(message) => Some(message),
    };
    if let Some(line) = refused {
        return Ok(refuse(
            VERB,
            &format!(
                "the running daemon did not take this machine's files: {line}; fix them and \
                 run afkd reload"
            ),
        ));
    }
    Ok(match file_services() {
        Ok(services) => arm_services(
            &mut target,
            &family_heads(&services.arm),
            &family_heads(&services.parked),
        ),
        Err(err) => refuse(
            VERB,
            &format!(
                "cannot read which services start with the daemon: {err}; afkd start \
                 <service> arms each"
            ),
        ),
    })
}

/// The services of a daemon's snapshot a stop has work to do for, one name per instance
/// family: a stopped or crashed one has none.
fn live_families(services: &[ServiceState]) -> Vec<String> {
    let live: Vec<String> = services
        .iter()
        .filter(|service| !reads_stopped(&service.state))
        .map(|service| service.name.clone())
        .collect();
    family_heads(&live)
}

/// `names` less every copy whose base is among them, since a verb sent to a base reaches each
/// of its copies.
fn family_heads(names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|name| instance_base(name).is_none_or(|base| !names.iter().any(|n| n == base)))
        .cloned()
        .collect()
}

/// Prints each report as `afkd stop` does, a success on stdout and a failure on stderr, and
/// fails when any did.
fn print_reports(reports: &[Report]) -> Outcome {
    let mut outcome = Outcome::Success;
    for report in reports {
        if report.ok {
            stdout::line(&report.line);
        } else {
            eprintln!("{}", report.line);
            outcome = Outcome::Failure;
        }
    }
    outcome
}

/// The device flow: asks for a code, prints the link a person opens and the code the page
/// shows, and polls until the code is approved.
fn join_by_link(api: &Api, name: &str, server: &str) -> Result<Joined, String> {
    let code = api
        .device_code(name)
        .map_err(|fault| fault.message(server))?;
    stdout::line(format_args!(
        "Open this link to join {name} to an organization:"
    ));
    stdout::line(format_args!("  {}", code.verification_uri_complete));
    stdout::line(format_args!(
        "Check that the page shows the code {}. Waiting…",
        code.user_code
    ));
    let mut ask = || {
        api.device_token(&code.device_code)
            .map_err(|fault| fault.message(server))
    };
    poll_token(&mut ask, &code, &thread::sleep)
}

/// `afkd cloud leave`: takes the machine out of its organization and removes the credential at
/// `path`. A server that no longer has the machine counts as left; one that cannot be reached
/// keeps the machine in, so it and the organization's page agree.
fn leave(
    path: &Path,
    file_services: &dyn Fn() -> Result<FileServices, String>,
) -> Result<Outcome, DefaultConfigPathError> {
    const VERB: &str = "afkd cloud leave";
    let membership = match cloud::read_at(path) {
        Ok(Some(membership)) => membership,
        Ok(None) => {
            return Ok(refuse(
                VERB,
                "this machine is in no organization; afkd runs its own files",
            ))
        }
        // A file that does not read names no credential to leave with.
        Err(err) => {
            return match cloud::remove_at(path) {
                Ok(_) => {
                    stdout::line(format_args!(
                        "removed {}, which could not be read; the organization's page may \
                         still list this machine",
                        path.display()
                    ));
                    arm_running_daemon(file_services)
                }
                Err(removal) => Ok(refuse(
                    VERB,
                    &format!("{err}, and removing it failed: {removal}"),
                )),
            }
        }
    };
    let Membership {
        server,
        organization,
        machine,
        credential,
    } = &membership;
    warn_plain(server);
    match Api::new(server).leave(credential) {
        Ok(()) | Err(Fault::Refused) => {}
        Err(fault) => {
            return Ok(refuse(
                VERB,
                &format!(
                    "{}; this machine is still in {organization}",
                    fault.message(server)
                ),
            ))
        }
    }
    if let Err(err) = cloud::remove_at(path) {
        return Ok(refuse(
            VERB,
            &format!(
                "{machine} left {organization}, but {} could not be removed: {err}; remove it \
                 by hand",
                path.display()
            ),
        ));
    }
    stdout::line(format_args!(
        "{machine} left {organization}: afkd runs this machine's own files again."
    ));
    arm_running_daemon(file_services)
}

/// Prints `message` on stderr, prefixed `verb: `, and fails.
fn refuse(verb: &str, message: &str) -> Outcome {
    eprintln!("{verb}: {message}");
    Outcome::Failure
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};

    use afkd_wire::cloud::{CloudInstall, Problem, ProblemKind};

    use super::*;

    fn answer(status: u16, body: &str) -> Answer {
        Answer {
            status,
            body: body.to_owned(),
        }
    }

    fn joined() -> Joined {
        Joined {
            credential: "afk_machine_Qm9vZ2xlIGlzIG5vdCBhIGNyZWRlbnRpYWwgYXQgYWxs".to_owned(),
            organization: "acme".to_owned(),
            machine: "orbit-日本".to_owned(),
        }
    }

    fn code(interval: u64, expires_in: u64) -> DeviceAuthorization {
        DeviceAuthorization {
            device_code: "Zm9vYmFyYmF6".to_owned(),
            user_code: "WDJB-MJHT".to_owned(),
            verification_uri_complete: "https://app.afkd.sh/device?code=WDJB-MJHT".to_owned(),
            expires_in,
            interval,
        }
    }

    fn error(code: &str) -> TokenAnswer {
        TokenAnswer::Error(code.to_owned())
    }

    #[test]
    fn the_server_url_is_the_default_or_an_http_override_without_its_trailing_slash() {
        let from = |value: Option<&str>| server_url_from(value.map(str::to_owned));
        assert_eq!(from(None), Ok("https://app.afkd.sh".to_owned()));
        assert_eq!(from(Some("")), Ok("https://app.afkd.sh".to_owned()));
        assert_eq!(
            from(Some("https://app.afkd.sh/")),
            Ok("https://app.afkd.sh".to_owned())
        );
        assert_eq!(
            from(Some("http://127.0.0.1:8080/")),
            Ok("http://127.0.0.1:8080".to_owned())
        );
        for url in ["ftp://127.0.0.1:21", "HTTPS://x"] {
            assert_eq!(
                from(Some(url)),
                Err(format!(
                    "AFKD_CLOUD_URL is {url}: afkd's server is an https:// or http:// address"
                )),
                "{url}"
            );
        }
    }

    #[test]
    fn each_contract_answer_parses() {
        let code = parse_device_code(&answer(
            200,
            r#"{"device_code":"Zm9v","user_code":"WDJB-MJHT",
                "verification_uri":"https://app.afkd.sh/device",
                "verification_uri_complete":"https://app.afkd.sh/device?code=WDJB-MJHT",
                "expires_in":900,"interval":5}"#,
        ))
        .unwrap();
        assert_eq!(
            (code.device_code.as_str(), code.user_code.as_str()),
            ("Zm9v", "WDJB-MJHT")
        );
        assert_eq!(
            (
                code.expires_in,
                code.interval,
                code.verification_uri_complete.as_str()
            ),
            (900, 5, "https://app.afkd.sh/device?code=WDJB-MJHT")
        );

        let credential = &joined().credential;
        assert_eq!(
            parse_token(&answer(
                200,
                &format!(
                    r#"{{"access_token":"{credential}","token_type":"Bearer",
                        "organization":"acme","machine":"orbit-日本"}}"#
                ),
            )),
            Ok(TokenAnswer::Granted(joined()))
        );
        for code in [
            "authorization_pending",
            "expired_token",
            "invalid_grant",
            "unsupported_grant_type",
        ] {
            assert_eq!(
                parse_token(&answer(400, &format!(r#"{{"error":"{code}"}}"#))),
                Ok(error(code)),
                "{code}"
            );
        }

        assert_eq!(
            parse_key_join(&answer(
                201,
                &format!(
                    r#"{{"credential":"{credential}","organization":"acme","machine":"orbit-日本"}}"#
                ),
            )),
            Ok(joined())
        );
        assert_eq!(
            parse_key_join(&answer(
                401,
                r#"{"error":"the join key is missing, unknown or revoked"}"#
            )),
            Err(Fault::Said(
                "the join key is missing, unknown or revoked".to_owned()
            ))
        );
        assert_eq!(
            parse_key_join(&answer(
                400,
                r#"{"error":"a machine's name is 1 to 64 characters"}"#
            )),
            Err(Fault::Said(
                "a machine's name is 1 to 64 characters".to_owned()
            ))
        );

        for configurations in [&[][..], &["nightly", "媒体 builds"]] {
            let listed = serde_json::to_string(configurations).unwrap();
            assert_eq!(
                parse_identity(&answer(
                    200,
                    &format!(
                        r#"{{"organization":"acme","machine":"orbit","configurations":{listed}}}"#
                    )
                )),
                Ok(Identity {
                    organization: "acme".to_owned(),
                    machine: "orbit".to_owned(),
                    configurations: configurations.iter().map(ToString::to_string).collect(),
                })
            );
        }
        let removed = "{\"error\":\"this machine was removed from its organization, or the key \
                       it joined with was revoked\"}";
        assert_eq!(parse_identity(&answer(401, removed)), Err(Fault::Refused));
        assert_eq!(parse_left(&answer(204, "")), Ok(()));
        assert_eq!(parse_left(&answer(401, removed)), Err(Fault::Refused));
    }

    #[test]
    fn an_answer_afkd_cannot_read_is_an_error_naming_its_endpoint() {
        let unread = |fault: Fault| match fault {
            Fault::Said(sentence) => sentence,
            other => panic!("not a sentence: {other:?}"),
        };
        let sentence = unread(parse_device_code(&answer(200, "<html>")).unwrap_err());
        assert!(
            sentence
                .starts_with("POST /api/device/code answered 200 with a body afkd cannot read: "),
            "{sentence}"
        );
        let sentence = unread(parse_key_join(&answer(201, r#"{"credential":"x"}"#)).unwrap_err());
        assert!(
            sentence.starts_with("POST /api/machines answered 201 with a body afkd cannot read: "),
            "{sentence}"
        );
        let sentence = unread(parse_identity(&answer(200, "{}")).unwrap_err());
        assert!(
            sentence.starts_with("GET /api/machine answered 200 "),
            "{sentence}"
        );
        // A refusal with no sentence, from a proxy in front of the server, names the status.
        assert_eq!(
            parse_token(&answer(502, "Bad Gateway")),
            Err(Fault::Said(
                "POST /api/device/token answered 502 with no reason".to_owned()
            ))
        );
        assert_eq!(
            parse_left(&answer(500, "")),
            Err(Fault::Said(
                "DELETE /api/machine answered 500 with no reason".to_owned()
            ))
        );
    }

    #[test]
    fn next_poll_follows_every_rfc_8628_code() {
        let five = Duration::from_secs(5);
        let left = Duration::from_mins(15);
        assert_eq!(
            next_poll(TokenAnswer::Granted(joined()), five, left),
            Poll::Joined(joined())
        );
        assert_eq!(
            next_poll(error("authorization_pending"), five, left),
            Poll::Wait(five)
        );
        assert_eq!(
            next_poll(error("slow_down"), five, left),
            Poll::Wait(Duration::from_secs(10))
        );
        assert_eq!(
            next_poll(error("expired_token"), five, left),
            Poll::Fail(EXPIRED.to_owned())
        );
        for (code, says) in [
            ("access_denied", "declined"),
            ("invalid_grant", "no such code"),
            (
                "unsupported_grant_type",
                "refused the code: unsupported_grant_type",
            ),
        ] {
            match next_poll(error(code), five, left) {
                Poll::Fail(reason) => assert!(reason.contains(says), "{code}: {reason}"),
                other => panic!("{code} polls on: {other:?}"),
            }
        }
        // A wait that would outlast the code ends the poll, however it is asked for.
        assert_eq!(
            next_poll(error("authorization_pending"), five, Duration::from_secs(4)),
            Poll::Fail(EXPIRED.to_owned())
        );
        assert_eq!(
            next_poll(error("slow_down"), five, Duration::from_secs(9)),
            Poll::Fail(EXPIRED.to_owned())
        );
        assert_eq!(
            next_poll(error("slow_down"), five, Duration::from_secs(10)),
            Poll::Wait(Duration::from_secs(10))
        );
    }

    /// Runs [`poll_token`] over `answers` in order, with a sleep that records its waits.
    fn polled(
        answers: Vec<Result<TokenAnswer, String>>,
        code: &DeviceAuthorization,
    ) -> (Result<Joined, String>, Vec<u64>, usize) {
        let mut answers = VecDeque::from(answers);
        let mut asked = 0;
        let waits = RefCell::new(Vec::new());
        let mut ask = || {
            asked += 1;
            answers.pop_front().expect("the poll asked past its script")
        };
        let sleep = |wait: Duration| waits.borrow_mut().push(wait.as_secs());
        let result = poll_token(&mut ask, code, &sleep);
        (result, waits.into_inner(), asked)
    }

    #[test]
    fn the_poll_waits_its_interval_and_slows_down_for_good() {
        let (result, waits, asked) = polled(
            vec![
                Ok(error("authorization_pending")),
                Ok(error("authorization_pending")),
                Ok(error("slow_down")),
                Ok(error("authorization_pending")),
                Ok(TokenAnswer::Granted(joined())),
            ],
            &code(5, 900),
        );
        assert_eq!(result, Ok(joined()));
        assert_eq!(
            waits,
            [5, 5, 10, 10],
            "slow_down lengthens every later wait"
        );
        assert_eq!(asked, 5);

        // The code's life runs out across the waits: 5 + 5 leaves 2, short of a third wait.
        let (result, waits, _) = polled(
            vec![
                Ok(error("authorization_pending")),
                Ok(error("authorization_pending")),
                Ok(error("authorization_pending")),
            ],
            &code(5, 12),
        );
        assert_eq!(result, Err(EXPIRED.to_owned()));
        assert_eq!(waits, [5, 5]);

        // A fault ends the poll at once, with no wait after it.
        let (result, waits, asked) = polled(
            vec![
                Ok(error("authorization_pending")),
                Err("cannot reach https://app.afkd.sh: connection refused".to_owned()),
            ],
            &code(5, 900),
        );
        assert_eq!(
            result,
            Err("cannot reach https://app.afkd.sh: connection refused".to_owned())
        );
        assert_eq!((waits, asked), (vec![5], 2));
    }

    #[test]
    fn the_show_block_aligns_its_values_and_says_what_no_configuration_means() {
        let identity = |configurations: &[&str]| Identity {
            organization: "acme".to_owned(),
            machine: "orbit-日本".to_owned(),
            configurations: configurations.iter().map(ToString::to_string).collect(),
        };
        assert_eq!(
            show_block(&identity(&[]), "https://app.afkd.sh", "not running"),
            "Organization    acme\n\
             Machine         orbit-日本\n\
             Configurations  none: it runs nothing until it is put in one\n\
             Server          https://app.afkd.sh\n\
             Daemon          not running\n"
        );
        assert_eq!(
            show_block(
                &identity(&["nightly", "媒体 builds"]),
                "http://127.0.0.1:8080",
                "runs 媒体 builds"
            ),
            "Organization    acme\n\
             Machine         orbit-日本\n\
             Configurations  nightly, 媒体 builds\n\
             Server          http://127.0.0.1:8080\n\
             Daemon          runs 媒体 builds\n"
        );
    }

    #[test]
    fn the_daemon_row_says_what_the_daemon_runs_and_how_it_links() {
        let block = |link: LinkState,
                     configurations: &[&str],
                     assigned: bool,
                     reason: Option<&str>| CloudStatus {
            server: "https://app.afkd.sh".to_owned(),
            link,
            configurations: configurations.iter().map(ToString::to_string).collect(),
            live_machines: BTreeMap::new(),
            assigned,
            reason: reason.map(str::to_owned),
            since_ms: 1_762_900_000_000,
            fault: None,
            installing: None,
            unpaid: false,
            unpooled: false,
            problems: Vec::new(),
        };
        let refused = "Connection refused (os error 111)";
        let cases = [
            (false, None, "not running"),
            (
                false,
                Some(block(LinkState::Connected, &["develop"], true, None)),
                "not running",
            ),
            (
                true,
                None,
                "runs this machine's own files: afkd reload links it",
            ),
            (
                true,
                Some(block(LinkState::Connecting, &[], false, None)),
                "connecting to https://app.afkd.sh",
            ),
            (
                true,
                Some(block(LinkState::Connected, &[], false, None)),
                "linked to https://app.afkd.sh: no configuration sent yet",
            ),
            (
                true,
                Some(block(LinkState::Connected, &["develop"], true, None)),
                "runs develop",
            ),
            (
                true,
                Some(block(LinkState::Connected, &["媒体 builds"], true, None)),
                "runs 媒体 builds",
            ),
            (
                true,
                Some(block(LinkState::Connected, &["develop", "ops"], true, None)),
                "runs develop, ops",
            ),
            (
                true,
                Some(block(LinkState::Connected, &[], true, None)),
                "in no configuration: it runs nothing",
            ),
            (
                true,
                Some(block(LinkState::Waiting, &[], false, Some(refused))),
                "waiting for https://app.afkd.sh (Connection refused (os error 111)): it runs \
                 nothing",
            ),
            (
                true,
                Some(block(
                    LinkState::Waiting,
                    &["媒体 builds"],
                    true,
                    Some(refused),
                )),
                "waiting for https://app.afkd.sh (Connection refused (os error 111)): it still \
                 runs 媒体 builds",
            ),
            (
                true,
                Some(block(LinkState::Waiting, &["develop"], true, None)),
                "waiting for https://app.afkd.sh: it still runs develop",
            ),
            (
                true,
                Some(block(
                    LinkState::Waiting,
                    &["develop", "媒体 builds"],
                    true,
                    Some(refused),
                )),
                "waiting for https://app.afkd.sh (Connection refused (os error 111)): it still \
                 runs develop, 媒体 builds",
            ),
            (
                true,
                Some(block(LinkState::Refused, &[], true, None)),
                "refused by https://app.afkd.sh: it runs nothing",
            ),
        ];
        for (running, cloud, want) in cases {
            assert_eq!(
                daemon_row(running, cloud.as_ref(), "acme", "orbit"),
                want,
                "{cloud:?}"
            );
        }

        // Each configuration it runs is named with the count of its live machines, the singular
        // at one; one the block gives no count for is named bare.
        let live = |link: LinkState, counts: &[(&str, Option<usize>)]| {
            let names: Vec<&str> = counts.iter().map(|(name, _)| *name).collect();
            CloudStatus {
                live_machines: counts
                    .iter()
                    .filter_map(|(name, count)| Some(((*name).to_owned(), (*count)?)))
                    .collect(),
                ..block(link, &names, true, None)
            }
        };
        let cases = [
            (
                live(LinkState::Connected, &[("develop", Some(2))]),
                "runs develop  2 machines live",
            ),
            (
                live(
                    LinkState::Connected,
                    &[("develop", Some(1)), ("ops", Some(1))],
                ),
                "runs develop  1 machine live, ops  1 machine live",
            ),
            (
                live(LinkState::Connected, &[("媒体 builds", Some(3))]),
                "runs 媒体 builds  3 machines live",
            ),
            (
                live(
                    LinkState::Waiting,
                    &[("develop", Some(2)), ("媒体 builds", None)],
                ),
                "waiting for https://app.afkd.sh: it still runs develop  2 machines live, 媒体 \
                 builds",
            ),
        ];
        for (cloud, want) in cases {
            assert_eq!(
                daemon_row(true, Some(&cloud), "acme", "orbit"),
                want,
                "{cloud:?}"
            );
        }

        // While a configuration's plugins install, and once one could not be.
        let installing = |configuration: &str| {
            Some(CloudInstall {
                configuration: configuration.to_owned(),
                plugins: vec!["@acme/jobs".to_owned(), "@acme/notes".to_owned()],
            })
        };
        let fault = "媒体 builds's last save does not run, so it keeps running the one before: \
                     plugin `@acme/jobs` could not be installed: no plugin named `@acme/jobs` is \
                     listed in the index at https://afkd.sh/plugins.json";
        let first = "媒体 builds does not run: plugin `@acme/jobs` could not be installed: the \
                     index resolves `@acme/jobs` to file:///srv/ジョブ.git, which could not be \
                     fetched";
        let cases = [
            (
                CloudStatus {
                    installing: installing("媒体 builds"),
                    ..block(LinkState::Connected, &[], true, None)
                },
                "in 媒体 builds, installing @acme/jobs, @acme/notes first: it runs nothing yet"
                    .to_owned(),
            ),
            (
                CloudStatus {
                    installing: installing("媒体 builds"),
                    ..block(LinkState::Connected, &["develop"], true, None)
                },
                "runs develop; installing @acme/jobs, @acme/notes for 媒体 builds".to_owned(),
            ),
            (
                CloudStatus {
                    installing: installing("develop"),
                    ..block(LinkState::Waiting, &["develop"], true, Some(refused))
                },
                "waiting for https://app.afkd.sh (Connection refused (os error 111)): it still \
                 runs develop; installing @acme/jobs, @acme/notes for develop"
                    .to_owned(),
            ),
            (
                CloudStatus {
                    fault: Some(fault.to_owned()),
                    ..block(LinkState::Connected, &["媒体 builds"], true, None)
                },
                format!("runs 媒体 builds; {fault}"),
            ),
            (
                CloudStatus {
                    fault: Some(first.to_owned()),
                    ..block(LinkState::Connected, &[], true, None)
                },
                format!("runs nothing; {first}"),
            ),
            (
                CloudStatus {
                    fault: Some(fault.to_owned()),
                    ..block(LinkState::Waiting, &["媒体 builds"], true, None)
                },
                format!("waiting for https://app.afkd.sh: it still runs 媒体 builds; {fault}"),
            ),
        ];
        for (cloud, want) in cases {
            assert_eq!(
                daemon_row(true, Some(&cloud), "acme", "orbit"),
                want,
                "{cloud:?}"
            );
        }

        // An organization not paid for: the daemon runs nothing, whatever its link last said.
        let unpaid = |link: LinkState| CloudStatus {
            unpaid: true,
            ..block(link, &[], true, None)
        };
        let cases = [
            (
                unpaid(LinkState::Connected),
                "媒体-team is not paid for: it runs nothing until an owner pays for it",
            ),
            (
                unpaid(LinkState::Refused),
                "refused by https://app.afkd.sh: it runs nothing",
            ),
        ];
        for (cloud, want) in cases {
            assert_eq!(
                daemon_row(true, Some(&cloud), "媒体-team", "orbit"),
                want,
                "{cloud:?}"
            );
        }

        // A machine in no pool: the daemon runs nothing, whatever its link last said, and an
        // organization not paid for says so first.
        let unpooled = |link: LinkState, unpaid: bool| CloudStatus {
            unpaid,
            unpooled: true,
            ..block(link, &[], true, None)
        };
        let cases = [
            (
                unpooled(LinkState::Connected, false),
                "orbit is in no pool of 媒体-team: it runs nothing until it is added to one on \
                 https://app.afkd.sh",
            ),
            (
                unpooled(LinkState::Refused, false),
                "refused by https://app.afkd.sh: it runs nothing",
            ),
            (
                unpooled(LinkState::Connected, true),
                "媒体-team is not paid for: it runs nothing until an owner pays for it",
            ),
        ];
        for (cloud, want) in cases {
            assert_eq!(
                daemon_row(true, Some(&cloud), "媒体-team", "orbit"),
                want,
                "{cloud:?}"
            );
        }
    }

    #[test]
    fn the_problems_block_lists_each_problem_newest_first_and_is_absent_with_none() {
        let block = |problems: Vec<Problem>| CloudStatus {
            server: "https://app.afkd.sh".to_owned(),
            link: LinkState::Connected,
            configurations: vec!["develop".to_owned()],
            live_machines: BTreeMap::new(),
            assigned: true,
            reason: None,
            since_ms: 1_762_900_000_000,
            fault: None,
            installing: None,
            unpaid: false,
            unpooled: false,
            problems,
        };
        let problem = |kind, at_ms, what: &str, lines: &[&str]| Problem {
            kind,
            at_ms,
            what: what.to_owned(),
            lines: lines.iter().map(ToString::to_string).collect(),
            configuration: None,
            service: None,
            instance: None,
            run: None,
            log: None,
        };
        assert_eq!(problems_block(None), "");
        assert_eq!(problems_block(Some(&block(Vec::new()))), "");
        assert_eq!(
            problems_block(Some(&block(vec![
                problem(
                    ProblemKind::Config,
                    1_794_727_739_999,
                    "The config of develop does not load",
                    &[
                        "daemon.afk:4:3: error: unknown setting \"evrey\" for service(interval)",
                        "jobs/ジョブ.afk:7:5: error: `sya` is not defined",
                    ],
                ),
                problem(
                    ProblemKind::Disk,
                    1_794_727_000_000,
                    "Disk is 94 % full",
                    &[]
                ),
            ]))),
            "\nProblems, newest first:\n\
             \x20 2026-11-15 07:28 UTC  The config of develop does not load\n\
             \x20   daemon.afk:4:3: error: unknown setting \"evrey\" for service(interval)\n\
             \x20   jobs/ジョブ.afk:7:5: error: `sya` is not defined\n\
             \x20 2026-11-15 07:16 UTC  Disk is 94 % full\n"
        );
    }

    #[test]
    fn a_join_stops_each_live_family_once() {
        let state = |name: &str, state: &str| ServiceState {
            name: name.to_owned(),
            state: state.to_owned(),
            ..ServiceState::default()
        };
        // A pool's copies go with their base, a copy whose base is stopped goes alone, and a
        // stopped or crashed service has nothing to stop. A group's dotted name is no copy.
        let services = [
            state("ticker", "armed"),
            state("pool", "busy"),
            state("pool.1", "armed"),
            state("pool.2", "queued"),
            state("lone.1", "armed"),
            state("lone", "stopped"),
            state("spare", "stopped"),
            state("gone", "crashed"),
            state("lunchbox.develop", "checking"),
            state("ビルド", "starting"),
        ];
        assert_eq!(
            live_families(&services),
            ["ticker", "pool", "lone.1", "lunchbox.develop", "ビルド"]
        );
        let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            family_heads(&names(&["pool.0", "pool.1", "later"])),
            ["pool.0", "pool.1", "later"],
            "with no bare base, each copy is its own"
        );
    }

    #[test]
    fn debug_leaves_every_secret_out() {
        let shown = [
            format!(
                "{:?}",
                CloudAction::Join {
                    key: Some("afk_join_c2VjcmV0".to_owned())
                }
            ),
            format!("{:?}", joined()),
            format!("{:?}", code(5, 900)),
        ];
        for (shown, secret) in shown
            .iter()
            .zip(["afk_join_", "afk_machine_", "Zm9vYmFyYmF6"])
        {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
}
