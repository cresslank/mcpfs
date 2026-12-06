use std::io;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};
use rmcp::service::{RoleClient, ServiceRole};
use rmcp::transport::{
    Transport,
    async_rw::{AsyncRwTransport, DEFAULT_MAX_LINE_LENGTH},
};
use serde_json::Value;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, sleep_until};

use crate::catalog_result::CatalogRequests;
use crate::mcp::{RETIRE_GRACE, TransportFault};

/// Use the SDK's bounded newline transport with a raw result type so request
/// correlation can select the decoder before the SDK interprets the response.
#[derive(Clone, Copy, Debug)]
struct RawClient;

impl ServiceRole for RawClient {
    type Req = <RoleClient as ServiceRole>::Req;
    type Resp = <RoleClient as ServiceRole>::Resp;
    type Not = <RoleClient as ServiceRole>::Not;
    type PeerReq = <RoleClient as ServiceRole>::PeerReq;
    type PeerResp = Value;
    type PeerNot = <RoleClient as ServiceRole>::PeerNot;
    type InitializeError = <RoleClient as ServiceRole>::InitializeError;
    type Info = <RoleClient as ServiceRole>::Info;
    type PeerInfo = <RoleClient as ServiceRole>::PeerInfo;
    const IS_CLIENT: bool = true;
}

// The SDK reader only correlates oversized incoming requests, not replies.
// A reply's id can occur anywhere, so an oversized frame poisons the session.
struct BoundedStdout {
    inner: ChildStdout,
    line_bytes: usize,
    fault: Arc<watch::Sender<Option<TransportFault>>>,
}

impl AsyncRead for BoundedStdout {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let start = buf.filled().len();
        ready!(Pin::new(&mut self.inner).poll_read(cx, buf))?;
        for line in buf.filled()[start..].split_inclusive(|byte| *byte == b'\n') {
            let ended = line.ends_with(b"\n");
            self.line_bytes += line.len() - usize::from(ended);
            if self.line_bytes > DEFAULT_MAX_LINE_LENGTH {
                TransportFault::Oversized.report(&self.fault);
                return Poll::Ready(Err(io::ErrorKind::InvalidData.into()));
            }
            if ended {
                self.line_bytes = 0;
            }
        }
        Poll::Ready(Ok(()))
    }
}

pub(crate) struct StdioTransport {
    child: Child,
    peer_closed: bool,
    transport: AsyncRwTransport<RawClient, BoundedStdout, ChildStdin>,
    fault: Arc<watch::Sender<Option<TransportFault>>>,
    retirement: watch::Receiver<Option<TransportFault>>,
    last_write: Option<oneshot::Receiver<()>>,
    retire_at: Option<Instant>,
    catalog: CatalogRequests,
}

impl StdioTransport {
    pub(crate) fn spawn(
        mut command: Command,
        fault: Arc<watch::Sender<Option<TransportFault>>>,
    ) -> io::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child.stdout.take().expect("piped child stdout");
        let stdin = child.stdin.take().expect("piped child stdin");
        Ok(Self {
            child,
            peer_closed: false,
            fault: fault.clone(),
            retirement: fault.subscribe(),
            last_write: None,
            retire_at: None,
            transport: AsyncRwTransport::new(
                BoundedStdout {
                    inner: stdout,
                    line_bytes: 0,
                    fault,
                },
                stdin,
            )
            // The SDK counts the delimiter. Our limit applies to the JSON payload.
            .with_max_line_length(DEFAULT_MAX_LINE_LENGTH + 1),
            catalog: CatalogRequests::default(),
        })
    }
}

impl Transport<RoleClient> for StdioTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        self.catalog.sent(&message);
        // rmcp polls writes on separate tasks. Reserve their order here, before
        // polling can let a cancellation get ahead of its request.
        let (done, wait) = oneshot::channel();
        let previous = self.last_write.replace(wait);
        let fault = self.fault.clone();
        let send = self.transport.send(message);
        async move {
            let result = if let Some(previous) = previous
                && previous.await.is_err()
            {
                Err(io::ErrorKind::NotConnected.into())
            } else if fault.borrow().is_some() {
                Err(io::ErrorKind::NotConnected.into())
            } else {
                send.await
            };
            if let Err(error) = &result
                && (error.raw_os_error().is_some()
                    || matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::NotConnected
                            | io::ErrorKind::WriteZero
                    ))
            {
                TransportFault::StdioWrite.report(&fault);
            }
            let _ = done.send(());
            result
        }
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        loop {
            let message = tokio::select! {
                biased;
                _ = self.retirement.wait_for(Option::is_some) => None,
                message = self.transport.receive() => message,
                _ = self.child.wait() => None,
            };
            let Some(message) = message else {
                if self.fault.borrow().is_some() {
                    // Let the helper collect the fault before the mount goes away.
                    let deadline = *self.retire_at.get_or_insert_with(|| {
                        let _ = self.child.start_kill();
                        Instant::now() + RETIRE_GRACE
                    });
                    sleep_until(deadline).await;
                }
                self.peer_closed = true;
                return None;
            };
            match self.catalog.decode(message) {
                Ok(message) => return Some(message),
                Err(error) => eprintln!("mcpfs: decoding stdio response: {error}"),
            }
        }
    }

    async fn close(&mut self) -> io::Result<()> {
        let closed = self.transport.close().await;
        let reaped = if self.peer_closed {
            self.child.kill().await
        } else {
            match tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await {
                Ok(status) => status.map(|_| ()),
                Err(_) => self.child.kill().await,
            }
        };
        closed.and(reaped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn writes_request_before_cancellation_even_if_cancel_is_polled_first() {
        let mut command = Command::new("python3");
        command.args([
            "-c",
            r#"
import json, sys
request = json.loads(sys.stdin.readline())
cancel = json.loads(sys.stdin.readline())
assert request["method"] == "ping" and cancel["method"] == "notifications/cancelled"
assert request["id"] == cancel["params"]["requestId"]
print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": {}}), flush=True)
"#,
        ]);
        let mut transport = StdioTransport::spawn(command, Arc::default()).unwrap();
        let request = transport.send(
            serde_json::from_value(json!({"jsonrpc": "2.0", "id": 7, "method": "ping"})).unwrap(),
        );
        let mut cancel = std::pin::pin!(
            transport.send(
                serde_json::from_value(json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": {"requestId": 7}
                }))
                .unwrap(),
            )
        );

        // Poll the latter send before the executor has ever seen the request.
        let early = std::future::poll_fn(|cx| Poll::Ready(cancel.as_mut().poll(cx))).await;
        assert!(
            early.is_pending(),
            "cancel finished before the request was polled"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(request, cancel).unwrap();
            assert!(matches!(
                transport.receive().await,
                Some(ServerJsonRpcMessage::Response(response))
                    if response.id == rmcp::model::RequestId::Number(7)
            ));
            transport.close().await.unwrap();
        })
        .await
        .unwrap();
    }
}
