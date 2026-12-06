use std::collections::HashMap;
use std::future::ready;
use std::io;
use std::sync::Arc;

use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue};
use reqwest::{RequestBuilder, Response, StatusCode};
use rmcp::model::{
    ClientJsonRpcMessage, ClientNotification, ClientRequest, ErrorData, ServerJsonRpcMessage,
};
use rmcp::transport::common::client_side_sse::BoxedSseResponse;
use rmcp::transport::common::http_header::{
    EVENT_STREAM_MIME_TYPE, HEADER_LAST_EVENT_ID, HEADER_SESSION_ID, JSON_MIME_TYPE,
};
use rmcp::transport::streamable_http_client::{
    AuthRequiredError, InsufficientScopeError, StreamableHttpClient, StreamableHttpError,
    StreamableHttpPostResponse,
};
use serde_json::Value;
use sse_stream::SseStream;

use crate::catalog_result::{CatalogRequests, RawMessage};
use crate::credential::{BearerToken, UNAVAILABLE};

// Match the SDK's stdio frame and SSE event limits.
const MAX_BODY: usize = 16 * 1024 * 1024;

type HttpError = StreamableHttpError<reqwest::Error>;
type PostResponse = StreamableHttpPostResponse;

/// The SDK's reqwest backend buffers entire non-SSE POST responses before decoding.
/// Keep the SDK transport worker and bound responses and credentials here.
#[derive(Clone)]
pub(crate) struct BoundedHttpClient {
    client: reqwest::Client,
    catalog: Arc<CatalogRequests>,
    bearer_token: Option<BearerToken>,
}

impl BoundedHttpClient {
    pub(crate) fn new() -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: reqwest::Client::builder()
                // Match the SDK's defaults. Redirects can disclose caller-supplied headers.
                .pool_max_idle_per_host(0)
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .build()?,
            catalog: Arc::default(),
            bearer_token: None,
        })
    }

    pub(crate) fn with_bearer_token(mut self, bearer_token: Option<BearerToken>) -> Self {
        self.bearer_token = bearer_token;
        self
    }

    async fn send(
        &self,
        mut request: RequestBuilder,
        sdk_token: Option<String>,
        cached_only: bool,
    ) -> Result<(Response, Option<Arc<str>>), HttpError> {
        let token = match &self.bearer_token {
            Some(BearerToken::Command(command)) if cached_only => {
                Some(command.cached().ok_or_else(|| {
                    HttpError::AuthRequired(AuthRequiredError::new(UNAVAILABLE.into()))
                })?)
            }
            Some(BearerToken::Command(command)) => Some(
                command
                    .prepare()
                    .await
                    .map_err(|_| HttpError::UnexpectedServerResponse(UNAVAILABLE.into()))?,
            ),
            Some(BearerToken::Static(token)) => Some(token.clone()),
            None => sdk_token.map(Arc::from),
        };
        if let Some(token) = &token {
            request = request.bearer_auth(token.as_ref());
        }
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        if response.status() == StatusCode::UNAUTHORIZED
            && let (Some(BearerToken::Command(command)), Some(rejected)) =
                (&self.bearer_token, &token)
        {
            command.invalidate(rejected);
        }
        Ok((response, token))
    }

    fn decode(&self, body: &[u8]) -> serde_json::Result<ServerJsonRpcMessage> {
        if self.catalog.pending() {
            self.catalog.decode(serde_json::from_slice(body)?)
        } else {
            serde_json::from_slice(body)
        }
    }

    fn preserve_stream(
        &self,
        stream: BoxedSseResponse,
        token: Option<Arc<str>>,
    ) -> BoxedSseResponse {
        let catalog = self.catalog.clone();
        let bearer_token = self.bearer_token.clone();
        stream
            .map(move |event| {
                event.map(|mut event| {
                    if matches!(event.event.as_deref(), None | Some("") | Some("message"))
                        && (token.is_some() || catalog.pending())
                        && let Some(data) = &mut event.data
                        && let Ok(mut message) = serde_json::from_str::<RawMessage>(data)
                    {
                        let pending = catalog.pending() && catalog.preserve(&mut message);
                        let redacted = if let RawMessage::Error(error) = &mut message
                            && let Some(token) = &token
                        {
                            redact_peer_error(&mut error.error, bearer_token.as_ref(), token)
                        } else {
                            false
                        };
                        if pending || redacted {
                            *data =
                                serde_json::to_string(&message).expect("serializing a JSON result");
                        }
                    }
                    event
                })
            })
            .boxed()
    }
}

impl StreamableHttpClient for BoundedHttpClient {
    type Error = reqwest::Error;

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxedSseResponse, HttpError> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_token,
            headers,
            MAX_BODY,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_event_size: usize,
    ) -> Result<BoxedSseResponse, HttpError> {
        let mut request = self
            .client
            .get(uri.as_ref())
            .header(ACCEPT, [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "));
        if let Some(id) = &session_id {
            request = request.header(HEADER_SESSION_ID, id.as_ref());
        }
        // The SDK only resumes request-scoped streams after an event ID.
        let resuming = last_event_id.is_some();
        if let Some(id) = last_event_id {
            request = request.header(HEADER_LAST_EVENT_ID, id);
        }
        let (response, token) = self
            .send(with_headers(request, headers)?, auth_token, resuming)
            .await?;
        let status = response.status();
        match status {
            StatusCode::METHOD_NOT_ALLOWED => return Err(HttpError::ServerDoesNotSupportSse),
            StatusCode::NOT_FOUND if session_id.is_some() => return Err(HttpError::SessionExpired),
            // These variants tell the SDK not to reconnect with rejected credentials.
            StatusCode::UNAUTHORIZED => {
                return Err(HttpError::AuthRequired(AuthRequiredError::new(
                    "HTTP 401".into(),
                )));
            }
            StatusCode::FORBIDDEN => {
                return Err(HttpError::InsufficientScope(InsufficientScopeError::new(
                    "HTTP 403".into(),
                    None,
                )));
            }
            _ => {}
        }
        if !status.is_success() {
            return Err(response_error(status, "stream request rejected"));
        }
        if !has_type(&response, EVENT_STREAM_MIME_TYPE) && !has_type(&response, JSON_MIME_TYPE) {
            return Err(response_error(status, "unexpected content type"));
        }
        Ok(self.preserve_stream(bounded_sse(response, max_event_size), token))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), HttpError> {
        let request = self
            .client
            .delete(uri.as_ref())
            .header(HEADER_SESSION_ID, session_id.as_ref());
        // Do not start a credential helper while the mount is shutting down.
        let (response, _) = self
            .send(with_headers(request, headers)?, auth_token, true)
            .await?;
        let status = response.status();
        if status.is_success() || status == StatusCode::METHOD_NOT_ALLOWED {
            Ok(())
        } else {
            Err(response_error(status, "session close rejected"))
        }
    }

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<PostResponse, HttpError> {
        self.post_message_with_max_sse_event_size(
            uri, message, session_id, auth_token, headers, MAX_BODY,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_event_size: usize,
    ) -> Result<PostResponse, HttpError> {
        let mut request = self
            .client
            .post(uri.as_ref())
            .header(ACCEPT, [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "));
        request = with_headers(request, headers)?;
        if let Some(session_id) = &session_id {
            request = request.header(HEADER_SESSION_ID, session_id.as_ref());
        }
        // Only the caller can prepare credentials for these requests, before the
        // tool/read deadline starts. Never run a helper after either was queued.
        let cached_only = match &message {
            ClientJsonRpcMessage::Request(request) => matches!(
                request.request,
                ClientRequest::CallToolRequest(_) | ClientRequest::ReadResourceRequest(_)
            ),
            ClientJsonRpcMessage::Notification(notification) => matches!(
                notification.notification,
                ClientNotification::CancelledNotification(_)
            ),
            _ => false,
        };
        self.catalog.sent(&message);
        let (response, token) = self
            .send(request.json(&message), auth_token, cached_only)
            .await?;
        let status = response.status();
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(response_error(status, "authentication rejected"));
        }

        let expects_reply = matches!(message, ClientJsonRpcMessage::Request(_));
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT)
            || (status.is_success() && !expects_reply && response.content_length() == Some(0))
        {
            return Ok(PostResponse::Accepted);
        }
        if status == StatusCode::NOT_FOUND && session_id.is_some() {
            return Err(HttpError::SessionExpired);
        }
        let is_json = has_type(&response, JSON_MIME_TYPE);

        if !status.is_success() {
            // Sessionless discovery may fall back to initialize. Preserve only the
            // RPC code and request ID for routing; body text and headers are untrusted.
            let discovery_id = if session_id.is_none()
                && status.is_client_error()
                && let ClientJsonRpcMessage::Request(request) = &message
                && matches!(request.request, ClientRequest::DiscoverRequest(_))
            {
                Some(&request.id)
            } else {
                None
            };
            let rpc_error = if is_json {
                let body = response_body(response, status).await?;
                match self.decode(&body) {
                    Ok(ServerJsonRpcMessage::Error(error)) => Some(error),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(id) = discovery_id {
                let code = rpc_error.map_or(rmcp::model::ErrorCode::INVALID_REQUEST, |error| {
                    error.error.code
                });
                let error = ErrorData::new(
                    code,
                    format!("HTTP {status}: server/discover rejected"),
                    None,
                );
                return Ok(PostResponse::Json(
                    ServerJsonRpcMessage::error(error, Some(id.clone())),
                    None,
                ));
            }
            if let Some(error) = rpc_error {
                let data = ErrorData::new(
                    error.error.code,
                    format!("HTTP {status}: request rejected"),
                    None,
                );
                return Ok(PostResponse::Json(
                    ServerJsonRpcMessage::error(data, error.id),
                    None,
                ));
            }
            return Err(response_error(status, "request rejected"));
        }
        let response_session = response
            .headers()
            .get(HEADER_SESSION_ID)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);

        if is_json {
            let body = response_body(response, status).await?;
            return match self.decode(&body) {
                Ok(mut message) => {
                    if let ServerJsonRpcMessage::Error(error) = &mut message
                        && let Some(token) = &token
                    {
                        redact_peer_error(&mut error.error, self.bearer_token.as_ref(), token);
                    }
                    Ok(PostResponse::Json(message, response_session))
                }
                Err(_) if !expects_reply => Ok(PostResponse::Accepted),
                Err(_) => Err(response_error(status, "invalid JSON-RPC response")),
            };
        }
        if has_type(&response, EVENT_STREAM_MIME_TYPE) {
            return Ok(PostResponse::Sse(
                self.preserve_stream(bounded_sse(response, max_event_size), token),
                response_session,
            ));
        }
        Err(response_error(status, "unexpected content type"))
    }
}

// Tokens contain ASCII graphic bytes only, so the marker cannot contain a token.
const REDACTED: &str = "█";

fn redact_peer_error(error: &mut ErrorData, auth: Option<&BearerToken>, carrier: &str) -> bool {
    let recent = match auth {
        Some(BearerToken::Command(command)) => command.recent(),
        _ => [None, None],
    };
    let tokens = redaction_set(&recent, carrier);
    let message = redact_text(&error.message, &tokens);
    let mut changed = message.is_some();
    if let Some(message) = message {
        error.message = message.into();
    }
    if let Some(data) = &mut error.data {
        changed |= redact_value(data, &tokens);
    }
    changed
}

// The carrier's own token is always included: rotations during a pending
// request can push it out of the remembered generations.
fn redaction_set<'a>(recent: &'a [Option<Arc<str>>; 2], carrier: &'a str) -> Vec<&'a str> {
    let mut tokens = vec![carrier];
    tokens.extend(recent.iter().flatten().map(AsRef::as_ref));
    tokens.retain(|token| !token.is_empty());
    // Replace the longer first when one token contains the other.
    tokens.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    tokens.dedup();
    tokens
}

fn redact_text(text: &str, tokens: &[&str]) -> Option<String> {
    let mut replacement: Option<String> = None;
    for token in tokens.iter().copied().filter(|token| !token.is_empty()) {
        let text = replacement.as_deref().unwrap_or(text);
        if text.contains(token) {
            replacement = Some(text.replace(token, REDACTED));
        }
    }
    replacement
}

fn redact_value(value: &mut Value, tokens: &[&str]) -> bool {
    match value {
        Value::String(text) => match redact_text(text, tokens) {
            Some(redacted) => {
                *text = redacted;
                true
            }
            None => false,
        },
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= redact_value(item, tokens);
            }
            changed
        }
        Value::Object(object) => {
            let mut changed = false;
            let mut keys = Vec::new();
            object.retain(|key, value| {
                changed |= redact_value(value, tokens);
                if let Some(key) = redact_text(key, tokens) {
                    keys.push((key, value.take()));
                    false
                } else {
                    true
                }
            });
            changed |= !keys.is_empty();
            let mut collisions = 0usize;
            for (mut key, value) in keys {
                // Do not discard a value when its redacted key collides.
                let base = key.len();
                while object.contains_key(&key) {
                    collisions += 1;
                    key.truncate(base);
                    key.push_str(REDACTED);
                    // Fullwidth digits keep the synthetic suffix out of the ASCII token alphabet.
                    key.extend(
                        collisions
                            .to_string()
                            .bytes()
                            .map(|digit| char::from_u32(0xff10 + u32::from(digit - b'0')).unwrap()),
                    );
                }
                object.insert(key, value);
            }
            changed
        }
        _ => false,
    }
}

fn has_media_type(header: &str, expected: &str) -> bool {
    let media_type = header.split_once(';').map_or(header, |(value, _)| value);
    media_type.trim().eq_ignore_ascii_case(expected)
}

fn has_type(response: &Response, expected: &str) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .is_some_and(|ty| has_media_type(ty, expected))
}

fn with_headers(
    mut request: RequestBuilder,
    headers: HashMap<HeaderName, HeaderValue>,
) -> Result<RequestBuilder, HttpError> {
    for (name, value) in headers {
        if matches!(name.as_str(), "accept" | "mcp-session-id" | "last-event-id") {
            return Err(HttpError::ReservedHeaderConflict(name.to_string()));
        }
        request = request.header(name, value);
    }
    Ok(request)
}

fn response_error(status: StatusCode, message: &str) -> HttpError {
    HttpError::UnexpectedServerResponse(format!("HTTP {status}: {message}").into())
}

async fn response_body(mut response: Response, status: StatusCode) -> Result<Vec<u8>, HttpError> {
    let limit = MAX_BODY;
    let too_large = || response_error(status, "response body exceeds 16 MiB");
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::<u8>::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| response_error(status, "could not read response body"))?
    {
        if chunk.len() > limit - body.len() {
            return Err(too_large());
        }
        let needed = body.len() + chunk.len();
        if needed > body.capacity() {
            let capacity = needed.max(body.capacity().saturating_mul(2)).min(limit);
            body.reserve_exact(capacity - body.len());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Default)]
struct EventBytes {
    completed_lines: usize,
    current_line: usize,
    comment: bool,
    previous_cr: bool,
}

impl EventBytes {
    fn observe(&mut self, chunk: &[u8], limit: usize) -> io::Result<()> {
        for &byte in chunk {
            if std::mem::take(&mut self.previous_cr) && byte == b'\n' {
                continue;
            }
            match byte {
                b'\r' | b'\n' => {
                    self.previous_cr = byte == b'\r';
                    if self.current_line == 0 {
                        self.completed_lines = 0;
                    } else if !self.comment {
                        self.completed_lines =
                            self.completed_lines.saturating_add(self.current_line + 1);
                    }
                    self.current_line = 0;
                }
                _ => {
                    if self.current_line == 0 {
                        self.comment = byte == b':';
                    }
                    self.current_line += 1;
                }
            }
            if self.completed_lines.saturating_add(self.current_line) > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("SSE event exceeds {limit} bytes"),
                ));
            }
        }
        Ok(())
    }
}

fn bounded_sse(response: Response, limit: usize) -> BoxedSseResponse {
    // Check bytes before handing them to the SSE parser. Bound unfinished lines, including
    // comments, and reset the accumulated count at each blank line.
    let stream = response
        .bytes_stream()
        .scan(Some(EventBytes::default()), move |state, chunk| {
            let Some(mut bytes) = state.take() else {
                return ready(None);
            };
            let bounded = chunk.map_err(io::Error::other).and_then(|chunk| {
                bytes.observe(&chunk, limit)?;
                *state = Some(bytes);
                Ok(chunk)
            });
            ready(Some(bounded))
        });
    SseStream::from_bytes_stream(stream).boxed()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rmcp::model::{PingRequest, RequestId};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn rejects_advertised_and_streamed_oversize_before_eof() {
        let client = BoundedHttpClient::new().unwrap();
        for status in [StatusCode::OK, StatusCode::BAD_REQUEST] {
            for chunked in [false, true] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}", listener.local_addr().unwrap()).into();
                let serve = async {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut socket = BufReader::new(socket);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let framing = if chunked {
                        "Transfer-Encoding: chunked".to_owned()
                    } else {
                        format!("Content-Length: {}", MAX_BODY + 1)
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{framing}\r\n\r\n"
                    );
                    socket.write_all(head.as_bytes()).await.unwrap();
                    if chunked {
                        let chunk = vec![b' '; MAX_BODY / 4];
                        let chunk_start = format!("{:x}\r\n", chunk.len());
                        for _ in 0..4 {
                            socket.write_all(chunk_start.as_bytes()).await.unwrap();
                            socket.write_all(&chunk).await.unwrap();
                            socket.write_all(b"\r\n").await.unwrap();
                        }
                        socket.write_all(b"1\r\n \r\n").await.unwrap();
                    }
                    // Keep the connection open so the client cannot rely on EOF to reject it.
                    std::future::pending::<()>().await;
                };
                let request = async {
                    let message = ClientJsonRpcMessage::request(
                        ClientRequest::PingRequest(PingRequest::default()),
                        RequestId::Number(1),
                    );
                    client
                        .post_message(url, message, None, None, HashMap::new())
                        .await
                        .unwrap_err()
                };
                let err = tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::select! {
                        error = request => error,
                        _ = serve => unreachable!(),
                    }
                })
                .await
                .expect("server is still holding the response open");
                assert!(err.to_string().contains("body exceeds"), "{err}");
                if !status.is_success() {
                    assert!(err.to_string().contains(status.as_str()), "{err}");
                }
            }
        }
    }

    #[tokio::test]
    async fn post_recognizes_media_types_case_insensitively_with_parameters() {
        let client = BoundedHttpClient::new().unwrap();
        let json = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        for (content_type, body, sse) in [
            ("Application/JSON; charset=utf-8", json.to_owned(), false),
            (
                "Text/Event-Stream; charset=utf-8",
                format!("data: {json}\n\n"),
                true,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap()).into();
            let fixture = async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut headers = String::new();
                loop {
                    headers.clear();
                    assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
                    if headers == "\r\n" {
                        break;
                    }
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            };
            let message = ClientJsonRpcMessage::request(
                ClientRequest::PingRequest(PingRequest::default()),
                RequestId::Number(1),
            );
            let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    fixture,
                    client.post_message(url, message, None, None, HashMap::new())
                )
            })
            .await
            .unwrap();
            let reply = result.unwrap();
            if sse {
                let PostResponse::Sse(mut events, _) = reply else {
                    panic!("expected an SSE response");
                };
                let event = events.next().await.unwrap().unwrap();
                assert_eq!(event.data.as_deref(), Some(json));
            } else {
                assert!(matches!(reply, PostResponse::Json(_, _)));
            }
        }
    }

    #[test]
    fn sse_limit_spans_chunks_and_resets_at_blank_lines() {
        let mut bytes = EventBytes::default();
        bytes.observe(b"data: 1\r", 8).unwrap();
        bytes.observe(b"\n\r\ndata: 2\n", 8).unwrap();
        assert!(bytes.observe(b"x", 8).is_err());
    }

    #[test]
    fn peer_errors_lose_a_carrier_token_that_two_rotations_replaced() {
        let recent = [Some("third-token".into()), Some("second-token".into())];
        let command = redaction_set(&recent, "first-token");
        assert_eq!(command, ["second-token", "first-token", "third-token"]);

        let mut error = ErrorData::internal_error(
            "rejected first-token",
            Some(serde_json::json!({"first-token": ["second-token third-token"]})),
        );
        let text = redact_text(&error.message, &command).unwrap();
        assert!(redact_value(error.data.as_mut().unwrap(), &command));
        assert_eq!(text, format!("rejected {REDACTED}"));
        assert_eq!(
            error.data.unwrap(),
            serde_json::json!({REDACTED: [format!("{REDACTED} {REDACTED}")]})
        );
        assert_eq!(redaction_set(&[None, None], "only"), ["only"]);
    }
}
