//! The http seam: [`HttpClient`], which sends the requests `std:net` makes (reference
//! §14.17). Satisfied in `afkd-system` and faked in tests, so the engine never opens a
//! socket itself. A request is afkd's own, sent from the daemon rather than from a confined
//! child, so the client is handed the run's [`SandboxStack`] and applies its network list
//! (§8.1) to every place it sends to, before it sends there.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use afkd_lang::Value;

use crate::eval::MAX_TEXT;
use crate::sandbox::SandboxStack;

/// The most redirects a request follows (§14.17); one more is [`HttpError::TooManyRedirects`].
pub const MAX_REDIRECTS: u32 = 10;

/// One request an http call sends.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// The method, upper-case: `GET`, `POST`, `PURGE`.
    pub method: String,
    /// The URL as the call was given it.
    pub url: String,
    /// The headers as the call was given them, with the content type [`with_content_type`]
    /// adds; the client adds a `User-Agent` when none is given.
    pub headers: Vec<(String, String)>,
    /// The body, `None` for a request that sends none.
    pub body: Option<String>,
    /// How long the whole call may take, redirects and the body included.
    pub timeout: Duration,
}

// Prints the host and the headers' names, leaving out the URL's path and query, the header
// values and the body, any of which may carry a credential.
impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("host", &host_of(&self.url))
            .field("headers", &headers)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// What a request got back: any status, 4xx and 5xx included.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpResponse {
    /// The status code.
    pub status: u16,
    /// The headers by lower-case name, a repeated header's values joined with `", "` in the
    /// order they came.
    pub headers: BTreeMap<String, String>,
    /// The body, its bytes read as UTF-8 with U+FFFD for any that are not.
    pub body: String,
}

/// Why a request got no answer: the `message` of the call's `net.Http_Error` (§14.17).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HttpError {
    /// The run's sandbox does not list where the request goes, so nothing was sent there.
    #[error("not sent: {} does not list {endpoint}", which(sandbox.as_deref()))]
    Confined {
        /// The sandbox whose own `network` list refused it, by its declared name.
        sandbox: Option<String>,
        /// Where the request was going, `host:port`.
        endpoint: String,
    },
    /// No whole answer came within the call's timeout.
    #[error("no answer within {}", interp_duration(*after))]
    TimedOut {
        /// The call's timeout.
        after: Duration,
    },
    /// The server redirected more than [`MAX_REDIRECTS`] times.
    #[error("more than {MAX_REDIRECTS} redirects")]
    TooManyRedirects,
    /// The response body is longer than [`MAX_TEXT`].
    #[error("the response body is over the {} MiB limit", MAX_TEXT >> 20)]
    TooLarge,
    /// Any other request that got no answer, with the client's reason: `connection refused`.
    #[error("{0}")]
    Failed(String),
}

/// Sends the requests `std:net` makes (§14.17): satisfied in `afkd-system`, faked in tests.
pub trait HttpClient {
    /// Sends `request` from a run confined by `sandbox`, outermost attachment first, and
    /// returns the response, whatever its status.
    ///
    /// # Errors
    ///
    /// An [`HttpError`] when the request got no answer: refused by the sandbox's network
    /// list before it was sent, or before a redirect was followed, timed out, redirected
    /// too often, answered with a body over the limit, or failed in the client.
    fn send(
        &self,
        request: &HttpRequest,
        sandbox: &SandboxStack,
    ) -> Result<HttpResponse, HttpError>;
}

/// The host part of `url` as written, with its port: its authority without any userinfo,
/// so neither a password, a path nor a query reaches the run tree. A URL with no `://` is
/// read from its start.
#[must_use]
pub fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
}

/// `url` as a run's tree may show it: the password of its userinfo written `***`
/// (`https://user:***@host/`), and a userinfo with no password, which is a token, written
/// `***` whole. A text with no `scheme://` is returned as it is.
#[must_use]
pub fn without_password(url: &str) -> String {
    let Some(start) = url.find("://").map(|at| at + 3) else {
        return url.to_owned();
    };
    let rest = &url[start..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let Some((userinfo, host)) = rest[..end].rsplit_once('@') else {
        return url.to_owned();
    };
    let shown = userinfo
        .split_once(':')
        .map_or_else(|| "***".to_owned(), |(user, _)| format!("{user}:***"));
    format!("{}{shown}@{host}{}", &url[..start], &rest[end..])
}

/// `headers` with the content type a request with `body` is sent with, unless one is given
/// under any case: `application/json` for a body that parses as one JSON value, and
/// `text/plain; charset=utf-8` for any other.
#[must_use]
pub fn with_content_type(body: &str, mut headers: Vec<(String, String)>) -> Vec<(String, String)> {
    if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        return headers;
    }
    let json = serde_json::from_str::<serde::de::IgnoredAny>(body).is_ok();
    let kind = if json {
        "application/json"
    } else {
        "text/plain; charset=utf-8"
    };
    headers.push(("content-type".to_owned(), kind.to_owned()));
    headers
}

/// The sandbox a refusal names: `sandbox "offline"`, or `the sandbox` when it has no name.
fn which(sandbox: Option<&str>) -> String {
    sandbox.map_or_else(
        || "the sandbox".to_owned(),
        |name| format!("sandbox \"{name}\""),
    )
}

/// `after` as `#{…}` writes a duration: `30s`, `1m30s`, `250ms`.
fn interp_duration(after: Duration) -> String {
    let ms = i64::try_from(after.as_millis()).unwrap_or(i64::MAX);
    Value::Duration(ms).interp_text().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_keeps_the_authority_and_drops_what_may_be_secret() {
        for (url, host) in [
            ("http://127.0.0.1:8080/ping", "127.0.0.1:8080"),
            ("https://api.acme.example", "api.acme.example"),
            (
                "https://user:tok@api.例え.jp:8443/v1?token=secret",
                "api.例え.jp:8443",
            ),
            ("https://api.example.com?token=secret", "api.example.com"),
            ("https://api.example.com#frag", "api.example.com"),
            ("http://[::1]:9000/x", "[::1]:9000"),
            ("api.example.com/v1/日本", "api.example.com"),
            ("", ""),
        ] {
            assert_eq!(host_of(url), host, "{url}");
        }
    }

    #[test]
    fn without_password_masks_the_userinfo_and_keeps_the_rest() {
        for (url, shown) in [
            (
                "https://user:tok@api.例え.jp:8443/v1?token=secret",
                "https://user:***@api.例え.jp:8443/v1?token=secret",
            ),
            (
                "https://tok@api.example.com/x",
                "https://***@api.example.com/x",
            ),
            ("https://u:p:q@h?a=b@c", "https://u:***@h?a=b@c"),
            ("http://127.0.0.1:8080/ping", "http://127.0.0.1:8080/ping"),
            ("https://h/a@b:c", "https://h/a@b:c"),
            ("not a url a:b@c", "not a url a:b@c"),
            ("", ""),
        ] {
            assert_eq!(without_password(url), shown, "{url}");
        }
    }

    #[test]
    fn a_body_is_json_when_it_parses_as_json_unless_a_content_type_is_given() {
        let kind = |body: &str, headers: &[(&str, &str)]| {
            let given = headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect();
            with_content_type(body, given)
        };
        let added = |value: &str| vec![("content-type".to_owned(), value.to_owned())];
        for body in ["{\"a\": \"日本 ✓\"}", "42", "\"x\"", "[1, 2]", " null "] {
            assert_eq!(kind(body, &[]), added("application/json"), "{body}");
        }
        for body in ["", "hej — 日本", "{\"a\":", "{} {}"] {
            assert_eq!(
                kind(body, &[]),
                added("text/plain; charset=utf-8"),
                "{body:?}"
            );
        }
        for name in ["Content-Type", "CONTENT-TYPE", "content-type"] {
            let given = [(name, "application/x-www-form-urlencoded")];
            assert_eq!(
                kind("{}", &given),
                vec![(
                    name.to_owned(),
                    "application/x-www-form-urlencoded".to_owned()
                )],
                "{name}"
            );
        }
    }

    #[test]
    fn each_error_says_why_no_answer_came() {
        for (error, message) in [
            (
                HttpError::Confined {
                    sandbox: Some("offline".into()),
                    endpoint: "api.例え.jp:443".into(),
                },
                "not sent: sandbox \"offline\" does not list api.例え.jp:443",
            ),
            (
                HttpError::Confined {
                    sandbox: None,
                    endpoint: "[::1]:9000".into(),
                },
                "not sent: the sandbox does not list [::1]:9000",
            ),
            (
                HttpError::TimedOut {
                    after: Duration::from_secs(30),
                },
                "no answer within 30s",
            ),
            (
                HttpError::TimedOut {
                    after: Duration::from_millis(90_250),
                },
                "no answer within 1m30s",
            ),
            (HttpError::TooManyRedirects, "more than 10 redirects"),
            (
                HttpError::TooLarge,
                "the response body is over the 16 MiB limit",
            ),
            (
                HttpError::Failed("connection refused".into()),
                "connection refused",
            ),
        ] {
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn a_request_prints_no_secret() {
        let request = HttpRequest {
            method: "GET".into(),
            url: "https://user:hunter2@api.example.com/v1?token=s3cret".into(),
            headers: vec![("authorization".into(), "Bearer s3cret".into())],
            body: Some("{\"password\": \"hunter2\"}".into()),
            timeout: Duration::from_secs(30),
        };
        let printed = format!("{request:?}");
        assert!(printed.contains("api.example.com") && printed.contains("authorization"));
        for secret in ["hunter2", "s3cret", "/v1"] {
            assert!(!printed.contains(secret), "{printed}");
        }
    }
}
