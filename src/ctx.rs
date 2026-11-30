//! Shared command building blocks.
//!
//! Each subcommand takes a `Ctx` and returns an `Output`. Errors ride in the
//! `error` field of `Output` so the caller can decide the exit code.

use anyhow::Result;
use serde_json::Value;

use crate::auth::{self, Auth};
use crate::open_cloud_errors;
use crate::output::{ErrorBody, Output};

/// One named URL segment, encoded exactly once from its raw UTF-8 value.
/// Reject empty/dot-only segments: URL parsers normalize these structurally,
/// including percent-encoded dots. All other bytes outside RFC 3986 unreserved
/// characters are encoded; literal percent signs are not pre-encoded input.
pub fn path_segment(value: &str) -> Result<String, ErrorBody> {
    if matches!(value, "" | "." | "..") {
        return Err(ErrorBody {
            code: "invalid_path_segment",
            message: "Named URL segments must not be empty, '.' or '..'".into(),
            status: None,
            detail: None,
            refs: None,
        });
    }
    const ENCODE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    Ok(percent_encoding::utf8_percent_encode(value, ENCODE).to_string())
}

/// Execution context.
pub struct Ctx {
    pub client: reqwest::Client,
    pub auth: Auth,
    /// Bounded retries for replay-safe HTTP methods only.
    pub retry: u32,
    pub api_host: String,
}

impl Ctx {
    pub fn new(auth: Auth, retry: u32) -> Result<Self> {
        Ok(Self {
            client: auth::http_client()?,
            auth,
            retry,
            api_host: auth::API_HOST.to_string(),
        })
    }

    /// Build an absolute URL. `path` starts with `/`.
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.api_host, path)
    }

    /// Attach the auth header. `Auth` decides the scheme.
    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth {
            Auth::ApiKey(key) => req.header("x-api-key", key),
            Auth::OAuth(token) => req.bearer_auth(token),
        }
    }

    /// Retry only safe HTTP methods (GET, HEAD, OPTIONS, TRACE). All other
    /// methods are sent once: a cloneable body does not imply idempotency.
    pub async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response, ErrorBody> {
        self.send_classified(req, RequestIntent::Mutating).await
    }

    /// A read-only query that uses a non-safe HTTP method (`analytics metrics`
    /// posts a query). It is still sent at most once, but a transient failure
    /// is not an unknown mutation: nothing was written, so the caller may
    /// safely repeat the read.
    pub async fn send_read_only(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ErrorBody> {
        self.send_classified(req, RequestIntent::ReadOnly).await
    }

    async fn send_classified(
        &self,
        req: reqwest::RequestBuilder,
        intent: RequestIntent,
    ) -> Result<reqwest::Response, ErrorBody> {
        let req = self.apply_auth(req).build().map_err(|err| ErrorBody {
            code: "invalid_request",
            message: format!("cannot build the request: {err}"),
            status: None,
            detail: None,
            refs: None,
        })?;
        if !req.method().is_safe() {
            return match self.client.execute(req).await {
                Ok(resp) if resp.status().is_redirection() => Err(redirect_refused(resp.status())),
                Ok(resp) if resp.status().as_u16() == 408 => {
                    let original = auth::error_from_response(resp).await;
                    Err(uncertain_outcome(
                        intent,
                        original.status,
                        format!(
                            "{}\n{}",
                            original.message,
                            original.detail.unwrap_or_default()
                        ),
                    ))
                }
                Ok(resp) if resp.status().as_u16() == 429 || resp.status().is_server_error() => {
                    let original = auth::error_from_response(resp).await;
                    Err(uncertain_outcome(
                        intent,
                        original.status,
                        format!(
                            "{}\n{}",
                            original.message,
                            original.detail.unwrap_or_default()
                        ),
                    ))
                }
                Ok(resp) => Ok(resp),
                Err(err) => Err(uncertain_outcome(intent, None, err.to_string())),
            };
        }
        let mut attempt = 0u32;
        loop {
            // Even safe methods cannot replay a streaming body.
            let this = match req.try_clone() {
                Some(ok) => ok,
                None => {
                    return match self.client.execute(req).await {
                        Ok(resp) if resp.status().is_redirection() => {
                            Err(redirect_refused(resp.status()))
                        }
                        Ok(resp) => Ok(resp),
                        Err(err) => Err(ErrorBody {
                            code: "network_error",
                            message: format!("cannot send the request: {err}"),
                            status: None,
                            detail: Some(
                                "This request streams a body, so it cannot be retried automatically"
                                    .into(),
                            ),
                            refs: None,
                        }),
                    };
                }
            };
            match self.client.execute(this).await {
                Ok(resp) => {
                    if resp.status().is_redirection() {
                        return Err(redirect_refused(resp.status()));
                    }
                    let status = resp.status().as_u16();
                    let retryable = status == 429 || status >= 500;
                    if retryable && attempt < self.retry {
                        let wait = backoff_ms(attempt, resp.headers());
                        attempt += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                        continue;
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    // Connection failures also retry.
                    if attempt < self.retry {
                        attempt += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(backoff_ms(
                            attempt,
                            &reqwest::header::HeaderMap::new(),
                        )))
                        .await;
                        continue;
                    }
                    return Err(ErrorBody {
                        code: "network_error",
                        message: format!("cannot send the request: {err}"),
                        status: None,
                        detail: None,
                        refs: None,
                    });
                }
            }
        }
    }

    /// GET that expects JSON.
    pub async fn get_json(&self, path: &str) -> Result<Value, ErrorBody> {
        let resp = self.send(self.client.get(self.url(path))).await?;
        self.json_or_error(resp).await
    }

    /// Publication start requests have uncertain outcomes after transport/5xx
    /// failures. Never retry them, even if a future body becomes cloneable.
    pub async fn send_once(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ErrorBody> {
        let resp = self.apply_auth(req).send().await.map_err(|err| ErrorBody {
            code: "network_error",
            message: format!("cannot send the request: {err}"),
            status: None,
            detail: Some(
                "Publication request sent at most once; reconcile its receipt before retrying"
                    .into(),
            ),
            refs: None,
        })?;
        if resp.status().is_redirection() {
            return Err(redirect_refused(resp.status()));
        }
        Ok(resp)
    }

    /// GET with query values encoded independently of the route.
    pub async fn get_json_query(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value, ErrorBody> {
        let resp = self
            .send(self.client.get(self.url(path)).query(query))
            .await?;
        self.json_or_error(resp).await
    }

    /// For deletes and other bodyless calls.
    pub async fn send_empty(&self, req: reqwest::RequestBuilder) -> Result<Value, ErrorBody> {
        let resp = self.send(req).await?;
        if !resp.status().is_success() {
            return Err(auth::error_from_response(resp).await);
        }
        let status = resp.status().as_u16();
        Ok(serde_json::json!({ "status": status }))
    }

    /// JSON on success, `ErrorBody` on failure.
    pub async fn json_or_error(&self, resp: reqwest::Response) -> Result<Value, ErrorBody> {
        if !resp.status().is_success() {
            return Err(auth::error_from_response(resp).await);
        }
        let text = resp.text().await.map_err(|e| ErrorBody {
            code: "read_error",
            message: format!("cannot read the response: {e}"),
            status: None,
            detail: None,

            refs: None,
        })?;
        // This helper requires a JSON success body. Documented no-body
        // operations use send_empty instead; an empty 200 is not valid JSON.
        parse_json_body(&text)
    }

    /// For operations whose documented success body is an empty object that
    /// the provider may send as no body at all (`RestartUniverseServersResponse`
    /// is "Empty response. May later contain a status."). An empty or
    /// whitespace-only 2xx becomes `{}`; any other body must still be JSON.
    pub async fn optional_json_or_error(
        &self,
        resp: reqwest::Response,
    ) -> Result<Value, ErrorBody> {
        if !resp.status().is_success() {
            return Err(auth::error_from_response(resp).await);
        }
        let text = resp.text().await.map_err(|e| ErrorBody {
            code: "read_error",
            message: format!("cannot read the response: {e}"),
            status: None,
            detail: None,
            refs: None,
        })?;
        if text.trim().is_empty() {
            return Ok(Value::Object(serde_json::Map::new()));
        }
        parse_json_body(&text)
    }
}

fn parse_json_body(text: &str) -> Result<Value, ErrorBody> {
    serde_json::from_str(text).map_err(|e| ErrorBody {
        code: "invalid_json",
        message: format!("the response is not JSON: {e}"),
        status: None,
        detail: Some(text.chars().take(400).collect()),
        refs: None,
    })
}

fn unknown_mutation_error(status: Option<u16>, detail: String) -> ErrorBody {
    ErrorBody {
        code: "mutation_outcome_unknown",
        message: "Mutation outcome is unknown; the request was sent at most once".into(),
        status,
        detail: Some(detail),
        refs: None,
    }
}

/// Whether a request can write anything: a non-safe HTTP method sent through
/// `send_read_only`, or an endpoint whose catalog entry is not `mutating`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestIntent {
    /// May change provider state. A transient failure is an unknown mutation.
    Mutating,
    /// Writes nothing. A non-safe method is still sent once.
    ReadOnly,
}

/// Transient failure for a request that was already sent at most once.
fn uncertain_outcome(intent: RequestIntent, status: Option<u16>, detail: String) -> ErrorBody {
    match intent {
        RequestIntent::Mutating => unknown_mutation_error(status, detail),
        RequestIntent::ReadOnly => ErrorBody {
            code: "read_outcome_unknown",
            message: match status {
                Some(status) => {
                    format!("Read-only query returned HTTP {status}; it was sent at most once")
                }
                None => "Read-only query did not complete; it was sent at most once".into(),
            },
            status,
            detail: Some(format!(
                "{detail}\nThis request does not mutate provider state, so repeating the read is safe"
            )),
            refs: None,
        },
    }
}

/// A 3xx response is never followed: another request would replay the mutation
/// and reqwest would forward `x-api-key` to the redirect target.
fn redirect_refused(status: reqwest::StatusCode) -> ErrorBody {
    ErrorBody {
        code: "unexpected_redirect",
        message: format!(
            "Open Cloud answered with HTTP {} instead of a final response",
            status.as_u16()
        ),
        status: Some(status.as_u16()),
        detail: Some(
            "rbxoc never follows redirects: replaying the request could repeat a mutation and would forward the API key to another origin"
                .into(),
        ),
        refs: None,
    }
}

/// Retry wait. Respects `Retry-After`.
fn backoff_ms(attempt: u32, headers: &reqwest::header::HeaderMap) -> u64 {
    if let Some(v) = headers.get("retry-after").and_then(|v| v.to_str().ok())
        && let Ok(secs) = v.trim().parse::<u64>()
    {
        return secs.saturating_mul(1000).min(60_000);
    }
    let base = 500u64;
    (base * 2u64.pow(attempt.min(5))).min(30_000)
}

// Failing after a mutation was sent is not an input problem. The
// response-validation codes are recognized here.

/// Codes for a request that already reached the provider, where the response
/// could not be used as a success receipt. For a mutation the caller must
/// reconcile the target instead of correcting CLI input and resubmitting; for a
/// read (`failure_for_endpoint` on a non-mutating endpoint) nothing was written
/// and repeating the read is safe.
pub(crate) fn is_post_send_validation(error_code: &str) -> bool {
    matches!(
        error_code,
        // A 2xx arrived but carried no usable resource id.
        "resource_id_missing"
            | "version_number_missing"
            | "asset_id_missing"
            | "operation_id_missing"
            // A 2xx arrived but described a different or malformed resource.
            | "invalid_asset_response"
            | "invalid_asset_version"
            | "place_response_invalid"
            | "place_response_mismatch"
            | "thumbnail_response_invalid"
            | "thumbnail_delete_failed"
            | "invalid_permissions_response"
            | "permission_grant_failed"
            // A completed operation reported its own failure, or never finished.
            | "operation_failed"
            | "operation_timeout"
            | "invalid_json"
            | "read_error"
    )
}

/// Build a failure `Output` from an `ErrorBody`, including hints.
pub fn failure(command: &str, error: ErrorBody) -> Output {
    failure_with_auth(command, error, "")
}

/// Failure output that names the credential family actually sent.
pub fn failure_with_auth(command: &str, error: ErrorBody, auth_kind: &str) -> Output {
    classified_failure(command, error, auth_kind, RequestIntent::Mutating)
}

/// What the failed request could have done to provider state, from the
/// catalog entry of the endpoint it targeted. A read (a GET, or the read-only
/// analytics query POST) writes nothing, so an unusable success body is not an
/// unconfirmed mutation. Anything else, including an unknown endpoint id, keeps
/// the conservative mutation classification.
fn endpoint_intent(endpoint_id: &str) -> RequestIntent {
    match crate::catalog::find(endpoint_id) {
        Some(entry) if !entry.mutating && entry.method != "LOCAL" => RequestIntent::ReadOnly,
        _ => RequestIntent::Mutating,
    }
}

fn classified_failure(
    command: &str,
    error: ErrorBody,
    auth_kind: &str,
    intent: RequestIntent,
) -> Output {
    let mut hints = Vec::new();
    if matches!(
        error.code,
        "mutation_outcome_unknown" | "publication_uncertain"
    ) {
        // Never pair an uncertain mutation with the generic 429/5xx retry advice.
        hints.push("Inspect the target resource, operation receipt, or delivery logs to reconcile whether the mutation took effect".into());
        hints.push("Do not repeat the mutation until its previous outcome is confirmed; automatic retries are disabled for mutations".into());
    } else if error.code == "unexpected_redirect" {
        hints.push("Check that the Open Cloud host is the documented one; rbxoc refuses redirects so it never replays a mutation or forwards an API key to another origin".into());
        hints.push("Inspect the target state before retrying; the request that produced this redirect was not resent".into());
    } else if error.code == "read_outcome_unknown" {
        hints.push("This was a read-only query: nothing was written, so running the same read again is safe".into());
        hints.push("Automatic retries stay disabled for non-safe HTTP methods even when the operation is read-only".into());
    } else if is_post_send_validation(error.code) && intent == RequestIntent::ReadOnly {
        // A read answered with a success status but an unusable body. Nothing
        // was written, and a GET may already have been replayed by --retry, so
        // the mutation-only "sent at most once" guidance does not apply.
        hints.push(
            "This was a read: nothing was written, so running the same read again is safe".into(),
        );
        hints.push("The provider answered with a success status, but its body could not be used as the documented result".into());
    } else if is_post_send_validation(error.code) {
        // The mutation was sent at most once and the provider answered. The
        // response is unusable as a success receipt, but correcting CLI input
        // does not reconcile that. Never emit generic input/retry advice here.
        hints.push("The mutation was sent at most once; do not resubmit it before confirming whether it took effect".into());
        hints.push("Inspect the target resource or operation receipt to reconcile the outcome, then decide whether anything remains to do".into());
    } else {
        if let Some(status) = error.status {
            hints.extend(auth::hints_for_status(status, auth_kind));
        }
        match error.code {
            "auth_missing" => {
                hints.push("Set RBXOC_API_KEY, or add RBXOC_API_KEY to the project's .env".into());
                hints.push("Run `rbxoc auth check` to inspect the credential state".into());
                if command != "auth" && command != "auth check" {
                    hints.push(format!(
                        "Run `rbxoc {command} --help` for the command that failed"
                    ));
                }
            }
            "invalid_query" | "invalid_value" | "invalid_document" | "invalid_message" => {
                hints.push(format!("Pass valid JSON for the input; run `rbxoc {command} --help` for argument details"));
            }
            // The envelope names the leaf clap matched. When nothing was
            // matched the placeholder `usage` must never become
            // `rbxoc usage --help`, which is not a command.
            "usage_error" => {
                if command != "usage" {
                    hints.push(format!(
                        "Run `rbxoc {command} --help` for the arguments this command accepts"
                    ));
                }
            }
            "invalid_json" | "read_error" | "operation_id_missing" | "asset_id_missing" => {
                // Post-send receipt problems; handled by is_post_send_validation.
            }
            "payment_source_missing" | "invalid_payment_source" => {
                hints.push("Pass --payment-source user or group only after confirming who pays the Robux fee".into());
            }
            // Fail-closed pre-flight: nothing was written, so the next step is to
            // clear the lock rather than to change the value.
            "entry_session_locked" => {
                hints.push("Ask the player to leave the experience first, or change the value through the game server that owns the session".into());
                hints.push("--ignore-session-lock exists only for sessions that are known to be dead; nothing was sent".into());
            }
            // Fail-closed pre-flight: correcting the CLI input would not help.
            "auth_kind_unsupported" => {
                hints.push(
                    "Supply the credential family this endpoint documents; no request was sent"
                        .into(),
                );
            }
            _ => {}
        }
        if hints.is_empty() {
            if error.code == "usage_error" {
                hints.push("Run `rbxoc --help` or `rbxoc <command> --help`".into());
            } else if error.code.contains("manifest")
                || error.code.contains("lock")
                || error.code.contains("registry")
            {
                hints.push("Inspect the manifest and lockfile with `rbxoc assets status --dir <project>`; correct the reported registry problem".into());
            } else if error.code.contains("file") || error.code.contains("path") {
                hints.push("Check the supplied file paths and read/write permissions against the reported error".into());
            } else {
                hints.push(format!("Run `rbxoc {command} --help` and correct the input described by the error before trying again"));
            }
        }
    }
    Output {
        ok: false,
        command: command.to_string(),
        summary: error.message.clone(),
        data: None,
        hints,
        error: Some(error),
    }
}

/// Failure output with catalog-backed permission hints for an endpoint.
pub fn failure_for_endpoint(
    command: &str,
    endpoint_id: &str,
    error: ErrorBody,
    auth: &Auth,
) -> Output {
    let error = open_cloud_errors::apply_endpoint_context(error, endpoint_id, auth.kind());
    let mut out = classified_failure(command, error, auth.kind(), endpoint_intent(endpoint_id));
    let Some(err) = out.error.as_ref() else {
        return out;
    };
    if err.code == "feature_not_enrolled" {
        return out;
    }
    if let Some(status) = err.status {
        out.hints
            .extend(open_cloud_errors::permission_hints_for_endpoint(
                endpoint_id,
                status,
            ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_segments_preserve_request_structure() {
        for (raw, expected) in [
            ("/", "%2F"),
            ("?", "%3F"),
            ("#", "%23"),
            (" ", "%20"),
            ("%", "%25"),
            ("日本語", "%E6%97%A5%E6%9C%AC%E8%AA%9E"),
            ("a/../b?x=1#frag", "a%2F..%2Fb%3Fx%3D1%23frag"),
            ("name-._~", "name-._~"),
            ("%2F", "%252F"),
        ] {
            let segment = path_segment(raw).unwrap();
            assert_eq!(segment, expected);
            let url =
                reqwest::Url::parse(&format!("https://example.invalid/entries/{segment}/tail"))
                    .unwrap();
            assert_eq!(url.path(), format!("/entries/{expected}/tail"));
            assert_eq!(url.query(), None);
            assert_eq!(url.fragment(), None);
        }
        for raw in ["", ".", ".."] {
            assert_eq!(path_segment(raw).unwrap_err().code, "invalid_path_segment");
        }
    }

    #[test]
    fn backoff_grows_and_caps() {
        let empty = reqwest::header::HeaderMap::new();
        assert_eq!(backoff_ms(0, &empty), 500);
        assert_eq!(backoff_ms(1, &empty), 1000);
        assert!(backoff_ms(10, &empty) <= 30_000);
    }

    #[test]
    fn backoff_respects_retry_after() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after", "3".parse().unwrap());
        assert_eq!(backoff_ms(0, &h), 3000);
        // Clamped at the ceiling.
        h.insert("retry-after", "9999".parse().unwrap());
        assert_eq!(backoff_ms(0, &h), 60_000);
    }

    #[test]
    fn failure_for_endpoint_adds_permission_hints() {
        let out = failure_for_endpoint(
            "analytics alerts list",
            "analytics.alert.list",
            ErrorBody {
                code: "http_403",
                message: "forbidden".into(),
                status: Some(403),
                detail: None,
                refs: None,
            },
            &Auth::ApiKey("k".into()),
        );
        assert!(
            out.hints
                .iter()
                .any(|h| h.contains("universe.analytics.alert:read"))
        );
    }

    #[test]
    fn failure_for_endpoint_skips_hints_when_not_enrolled() {
        let out = failure_for_endpoint(
            "analytics alerts list",
            "analytics.alert.list",
            ErrorBody {
                code: "feature_not_enrolled",
                message: "not enrolled".into(),
                status: Some(403),
                detail: None,
                refs: None,
            },
            &Auth::ApiKey("k".into()),
        );
        assert!(!out.hints.iter().any(|h| h.contains("Creator Dashboard")));
    }

    #[test]
    fn post_send_validation_never_suggests_correcting_the_input() {
        // Each of these is produced after the request reached the provider, so
        // "correct the input and try again" would duplicate a Game Pass,
        // publish another place version, or repeat an asset update/rollback.
        for code in [
            "resource_id_missing",
            "version_number_missing",
            "invalid_asset_response",
            "invalid_asset_version",
            "operation_id_missing",
            "place_response_invalid",
            "place_response_mismatch",
            "invalid_json",
        ] {
            let out = failure(
                "gamepass create",
                ErrorBody {
                    code,
                    message: "fixture post-send validation".into(),
                    status: None,
                    detail: None,
                    refs: None,
                },
            );
            assert!(!out.ok);
            assert!(!out.hints.is_empty(), "{code} must carry hints");
            for hint in &out.hints {
                assert!(
                    !hint.contains("correct the input") && !hint.contains("before trying again"),
                    "{code} emitted generic retry advice: {hint}"
                );
            }
            assert!(
                out.hints
                    .iter()
                    .any(|hint| hint.contains("sent at most once")),
                "{code} must say the mutation was sent once: {out:?}"
            );
            assert!(
                out.hints
                    .iter()
                    .any(|hint| hint.contains("Inspect the target")),
                "{code} must ask the caller to reconcile: {out:?}"
            );
        }
    }

    #[test]
    fn pre_request_validation_keeps_input_correction_hints() {
        for code in ["invalid_query", "invalid_value", "invalid_document"] {
            let out = failure(
                "analytics metrics",
                ErrorBody {
                    code,
                    message: "fixture pre-request validation".into(),
                    status: None,
                    detail: None,
                    refs: None,
                },
            );
            assert!(
                out.hints.iter().any(|hint| hint.contains("--help")),
                "{code} lost its input-correction hint: {out:?}"
            );
        }
    }

    #[test]
    fn failure_carries_hints_for_http_errors() {
        let out = failure(
            "test",
            ErrorBody {
                code: "http_403",
                message: "forbidden".into(),
                status: Some(403),
                detail: None,
                refs: None,
            },
        );
        assert!(!out.ok);
        assert!(!out.hints.is_empty());
    }

    #[test]
    fn endpoint_auth_context_cannot_replace_unknown_mutation_guidance() {
        let out = failure_for_endpoint(
            "analytics metrics",
            "analytics.metrics",
            unknown_mutation_error(Some(503), "fixture response lost".into()),
            &Auth::ApiKey("fixture-not-a-real-key".into()),
        );
        assert_eq!(out.error.unwrap().code, "mutation_outcome_unknown");
        assert!(out.hints.iter().any(|hint| hint.contains("reconcile")));
        assert!(!out.hints.iter().any(|hint| hint.contains("--retry")));
    }
}
