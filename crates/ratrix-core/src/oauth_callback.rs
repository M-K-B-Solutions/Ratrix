//! Pure RFC 8252 loopback redirect URI helpers and HTTP/1.1 callback parser.
//!
//! Zero `tokio` and zero `matrix-sdk` dependencies so callback request parsing,
//! HTML escaping, WHATWG port checks, and client URI validation are deterministically
//! unit-tested.

use std::{collections::HashMap, fmt};

use crate::domain::SecretString;

pub const OAUTH_CALLBACK_PATH: &str = "/oauth/callback";
pub const DEFAULT_OAUTH_CLIENT_URI: &str = "https://ratrix.dev";
pub const OAUTH_CLIENT_NAME: &str = "Ratrix Desktop";
pub const MAX_CALLBACK_REQUEST_BYTES: usize = 8192;

/// Validates `RATRIX_OAUTH_CLIENT_URI` override; falls back to `https://ratrix.dev`.
pub fn resolve_oauth_client_uri(override_env: Option<&str>) -> String {
    if let Some(raw) = override_env {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && trimmed.starts_with("https://")
            && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            let rest = &trimmed["https://".len()..];
            let host = rest.split('/').next().unwrap_or("");
            if !host.is_empty() && !host.starts_with('.') && !host.contains("..") {
                return trimmed.to_owned();
            }
        }
    }
    DEFAULT_OAUTH_CLIENT_URI.to_owned()
}

/// Returns `true` if `port` is blocked by Chromium/Firefox/WHATWG Fetch bad-port rules.
pub fn is_browser_blocked_port(port: u16) -> bool {
    matches!(
        port,
        0..=1023
            | 1719
            | 1720
            | 1723
            | 2049
            | 3659
            | 4045
            | 4190
            | 5060
            | 5061
            | 6000
            | 6566
            | 6665..=6669
            | 6697
            | 10080
    )
}

/// RFC 8252 §7.3 port-independent loopback redirect URI for MAS dynamic client registration.
#[inline]
pub fn build_registered_loopback_uri() -> String {
    format!("http://127.0.0.1{OAUTH_CALLBACK_PATH}")
}

/// Runtime IPv4 loopback redirect URI bound to the ephemeral OS-assigned port.
#[inline]
pub fn build_runtime_loopback_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}{OAUTH_CALLBACK_PATH}")
}

/// Constant-time string comparison for OAuth CSRF `state` parameters.
pub fn oauth_state_matches(actual: &str, expected: &str) -> bool {
    let a = actual.as_bytes();
    let b = expected.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0 && !a.is_empty()
}

/// Parsed OAuth 2.0 callback query payload.
#[derive(Clone, PartialEq, Eq)]
pub enum CallbackOutcome {
    Code {
        code: SecretString,
        state: SecretString,
    },
    Error {
        error: String,
        error_description: Option<String>,
        state: Option<SecretString>,
    },
    MissingParams,
}

impl fmt::Debug for CallbackOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Code { .. } => f
                .debug_struct("Code")
                .field("code", &"[REDACTED]")
                .field("state", &"[REDACTED]")
                .finish(),
            Self::Error {
                error,
                error_description,
                state,
            } => f
                .debug_struct("Error")
                .field("error", error)
                .field("error_description", error_description)
                .field("state", &state.as_ref().map(|_| "[REDACTED]"))
                .finish(),
            Self::MissingParams => f.write_str("MissingParams"),
        }
    }
}

/// Result of parsing a raw HTTP/1.x loopback request.
#[derive(Clone, PartialEq, Eq)]
pub enum CallbackParseResult {
    Callback {
        raw_query: SecretString,
        outcome: CallbackOutcome,
    },
    IgnoreProbe,
    Reject {
        status: u16,
        reason: &'static str,
    },
}

impl fmt::Debug for CallbackParseResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Callback { raw_query, outcome } => f
                .debug_struct("Callback")
                .field("raw_query", &"[REDACTED]")
                .field("raw_query_len", &raw_query.expose().len())
                .field("outcome", outcome)
                .finish(),
            Self::IgnoreProbe => f.write_str("IgnoreProbe"),
            Self::Reject { status, reason } => f
                .debug_struct("Reject")
                .field("status", status)
                .field("reason", reason)
                .finish(),
        }
    }
}

/// Parses an HTTP/1.x loopback request targeting `/oauth/callback`.
pub fn parse_http_callback_request(raw: &[u8]) -> CallbackParseResult {
    if raw.len() > MAX_CALLBACK_REQUEST_BYTES {
        return CallbackParseResult::Reject {
            status: 413,
            reason: "Request header too large",
        };
    }

    let Ok(text) = std::str::from_utf8(raw) else {
        return CallbackParseResult::Reject {
            status: 400,
            reason: "Invalid UTF-8 in HTTP request",
        };
    };

    let Some(request_line) = text.lines().next().map(str::trim_end) else {
        return CallbackParseResult::Reject {
            status: 400,
            reason: "Empty HTTP request",
        };
    };

    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return CallbackParseResult::Reject {
            status: 400,
            reason: "Missing HTTP method",
        };
    };
    let Some(target) = parts.next() else {
        return CallbackParseResult::Reject {
            status: 400,
            reason: "Missing HTTP request target",
        };
    };

    if method == "HEAD" || target == "/favicon.ico" {
        return CallbackParseResult::IgnoreProbe;
    }

    if method != "GET" {
        return CallbackParseResult::Reject {
            status: 405,
            reason: "Method not allowed",
        };
    }

    let (path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p, q.split('#').next().unwrap_or(q)),
        None => (target, ""),
    };

    if path != OAUTH_CALLBACK_PATH {
        return CallbackParseResult::Reject {
            status: 404,
            reason: "Unknown callback path",
        };
    }

    let params = parse_query_params(raw_query);
    let outcome = if let (Some(code), Some(state)) = (params.get("code"), params.get("state")) {
        if code.is_empty() || state.is_empty() {
            CallbackOutcome::MissingParams
        } else {
            CallbackOutcome::Code {
                code: SecretString::new(code.clone()),
                state: SecretString::new(state.clone()),
            }
        }
    } else if let Some(error) = params.get("error") {
        CallbackOutcome::Error {
            error: error.clone(),
            error_description: params.get("error_description").cloned(),
            state: params.get("state").cloned().map(SecretString::new),
        }
    } else {
        CallbackOutcome::MissingParams
    };

    CallbackParseResult::Callback {
        raw_query: SecretString::new(raw_query.to_owned()),
        outcome,
    }
}

fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = percent_decode_component(raw_k);
        let v = percent_decode_component(raw_v);
        map.insert(k, v);
    }
    map
}

fn percent_decode_component(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn escape_html_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

/// Builds a pure-monochrome HTTP/1.1 HTML response instructing the user to return to Ratrix.
pub fn build_monochrome_callback_html_response(
    success: bool,
    headline: &str,
    detail: &str,
) -> Vec<u8> {
    let tag = if success {
        "[AUTH: COMPLETE]"
    } else {
        "[AUTH: ERROR]"
    };
    let safe_headline = escape_html_text(headline);
    let safe_detail = escape_html_text(detail);

    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<title>Ratrix // Authentication</title>\
<style>\
html,body{{margin:0;padding:0;background:#0A0A0A;color:#F2F2F2;font-family:monospace;height:100%;display:flex;align-items:center;justify-content:center;}}\
.box{{background:#141414;border:2px solid #FFFFFF;padding:24px;max-width:460px;box-shadow:2px 2px 0 #525252;}}\
.tag{{display:inline-block;background:#FFFFFF;color:#000000;padding:2px 8px;font-weight:bold;font-size:12px;margin-bottom:12px;}}\
h1{{margin:0 0 8px 0;font-size:16px;color:#FFFFFF;}}\
p{{margin:0;font-size:13px;color:#B5B5B5;line-height:1.5;}}\
</style></head><body><div class=\"box\"><div class=\"tag\">{tag}</div>\
<h1>{safe_headline}</h1><p>{safe_detail}</p></div></body></html>"
    );

    format!(
        "HTTP/1.1 200 OK\r\n\
Content-Type: text/html; charset=utf-8\r\n\
Content-Length: {}\r\n\
Cache-Control: no-store\r\n\
Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'\r\n\
X-Content-Type-Options: nosniff\r\n\
Referrer-Policy: no-referrer\r\n\
X-Frame-Options: DENY\r\n\
Connection: close\r\n\r\n{}",
        html.len(),
        html
    )
    .into_bytes()
}

/// Builds a minimal HTTP/1.1 error/probe response (e.g. `404` for `/favicon.ico`).
pub fn build_plain_http_status_response(status: u16, reason: &str) -> Vec<u8> {
    let status_text = match status {
        400 => "400 Bad Request",
        404 => "404 Not Found",
        405 => "405 Method Not Allowed",
        413 => "413 Content Too Large",
        _ => "400 Bad Request",
    };
    format!(
        "HTTP/1.1 {status_text}\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
Content-Length: {}\r\n\
Cache-Control: no-store\r\n\
X-Content-Type-Options: nosniff\r\n\
Referrer-Policy: no-referrer\r\n\
X-Frame-Options: DENY\r\n\
Connection: close\r\n\r\n{}",
        reason.len(),
        reason
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::{
        build_monochrome_callback_html_response, build_registered_loopback_uri,
        build_runtime_loopback_uri, is_browser_blocked_port, oauth_state_matches,
        parse_http_callback_request, resolve_oauth_client_uri, CallbackOutcome,
        CallbackParseResult, DEFAULT_OAUTH_CLIENT_URI, MAX_CALLBACK_REQUEST_BYTES,
    };
    use crate::domain::SecretString;

    #[test]
    fn resolves_oauth_client_uri_safely() {
        assert_eq!(resolve_oauth_client_uri(None), DEFAULT_OAUTH_CLIENT_URI);
        assert_eq!(
            resolve_oauth_client_uri(Some("http://insecure.example")),
            DEFAULT_OAUTH_CLIENT_URI
        );
        assert_eq!(
            resolve_oauth_client_uri(Some("javascript:alert(1)")),
            DEFAULT_OAUTH_CLIENT_URI
        );
        assert_eq!(
            resolve_oauth_client_uri(Some("  https://app.example.org/ratrix  ")),
            "https://app.example.org/ratrix"
        );
        assert_eq!(
            build_registered_loopback_uri(),
            "http://127.0.0.1/oauth/callback"
        );
        assert_eq!(
            build_runtime_loopback_uri(45123),
            "http://127.0.0.1:45123/oauth/callback"
        );
        assert!(is_browser_blocked_port(80));
        assert!(is_browser_blocked_port(6667));
        assert!(!is_browser_blocked_port(45123));
    }

    #[test]
    fn parses_valid_code_error_favicon_and_rejects_invalid_requests() {
        let ok_req =
            b"GET /oauth/callback?code=abc123&state=csrf_xyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert_eq!(
            parse_http_callback_request(ok_req),
            CallbackParseResult::Callback {
                raw_query: SecretString::new("code=abc123&state=csrf_xyz"),
                outcome: CallbackOutcome::Code {
                    code: SecretString::new("abc123"),
                    state: SecretString::new("csrf_xyz"),
                },
            }
        );

        let cancel_req = b"GET /oauth/callback?error=access_denied&error_description=User+cancelled%20login&state=s1 HTTP/1.1\r\n\r\n";
        assert_eq!(
            parse_http_callback_request(cancel_req),
            CallbackParseResult::Callback {
                raw_query: SecretString::new(
                    "error=access_denied&error_description=User+cancelled%20login&state=s1"
                ),
                outcome: CallbackOutcome::Error {
                    error: "access_denied".to_owned(),
                    error_description: Some("User cancelled login".to_owned()),
                    state: Some(SecretString::new("s1")),
                },
            }
        );

        let fav_req = b"GET /favicon.ico HTTP/1.1\r\n\r\n";
        assert_eq!(
            parse_http_callback_request(fav_req),
            CallbackParseResult::IgnoreProbe
        );

        let head_req = b"HEAD /oauth/callback HTTP/1.1\r\n\r\n";
        assert_eq!(
            parse_http_callback_request(head_req),
            CallbackParseResult::IgnoreProbe
        );

        let wrong_path = b"GET /other HTTP/1.1\r\n\r\n";
        assert!(matches!(
            parse_http_callback_request(wrong_path),
            CallbackParseResult::Reject { status: 404, .. }
        ));

        let post_req = b"POST /oauth/callback?code=1&state=2 HTTP/1.1\r\n\r\n";
        assert!(matches!(
            parse_http_callback_request(post_req),
            CallbackParseResult::Reject { status: 405, .. }
        ));

        let huge = vec![b'A'; MAX_CALLBACK_REQUEST_BYTES + 1];
        assert!(matches!(
            parse_http_callback_request(&huge),
            CallbackParseResult::Reject { status: 413, .. }
        ));
    }

    #[test]
    fn monochrome_html_response_escapes_untrusted_text_and_sets_security_headers() {
        let resp = build_monochrome_callback_html_response(
            false,
            "Authorization <failed>",
            "Detail with <script>alert(\"xss\")</script> & 'quotes'",
        );
        let text = String::from_utf8(resp).expect("utf8");
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'\r\n"));
        assert!(text.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(text.contains("Referrer-Policy: no-referrer\r\n"));
        assert!(text.contains("X-Frame-Options: DENY\r\n"));
        assert!(text.contains("[AUTH: ERROR]"));
        assert!(!text.contains("<script>"));
        assert!(text.contains(
            "&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt; &amp; &#x27;quotes&#x27;"
        ));
    }

    #[test]
    fn oauth_callback_debug_redacts_codes_states_and_raw_query() {
        let parsed = parse_http_callback_request(
            b"GET /oauth/callback?code=secret_auth_code_999&state=secret_csrf_888 HTTP/1.1\r\n\r\n",
        );
        let dbg = format!("{parsed:?}");
        assert!(!dbg.contains("secret_auth_code_999"));
        assert!(!dbg.contains("secret_csrf_888"));
        assert!(dbg.contains("[REDACTED]"));

        let err_outcome = CallbackOutcome::Error {
            error: "access_denied".to_owned(),
            error_description: Some("denied".to_owned()),
            state: Some(SecretString::new("secret_err_state")),
        };
        let dbg_err = format!("{err_outcome:?}");
        assert!(!dbg_err.contains("secret_err_state"));
        assert!(dbg_err.contains("[REDACTED]"));

        assert!(oauth_state_matches("state_abc", "state_abc"));
        assert!(!oauth_state_matches("state_abc", "state_abd"));
        assert!(!oauth_state_matches("", ""));
    }
}
