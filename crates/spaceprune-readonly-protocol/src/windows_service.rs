//! Account-bound service transport for authenticated metadata requests.
mod framing;
use crate::{
    HelperError, MAX_REQUEST_BYTES, OperationContext, OperationTransfer, PreparedRequest,
    REQUEST_LIFETIME, ResourceBudget,
};
use framing::{read_frame, write_frame};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use spaceprune_access::PermissionOutcome;
use spaceprune_windows_elevation::*;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const SERVICE_PROTOCOL_VERSION: u16 = 1;
const RESPONSE_LIMIT: usize = 64 * 1024 * 1024;
const HEADROOM: usize = 64 * 1024;
const REQUEST_FRAME_LIMIT: usize = MAX_REQUEST_BYTES + HEADROOM;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CANCEL_GRACE: Duration = Duration::from_millis(200);
const MAX_INFLIGHT_WORKERS: usize = 4;

pub(crate) enum ExchangeError {
    ConnectLost,
    Outcome(PermissionOutcome),
}

struct InflightGuard(Arc<AtomicUsize>);
impl InflightGuard {
    fn try_acquire(counter: &Arc<AtomicUsize>) -> Option<Self> {
        counter
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_INFLIGHT_WORKERS).then_some(current + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(counter)))
    }
}
impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ServiceRequestEnvelope<T = Value> {
    Ping {
        protocol_version: u16,
    },
    Request {
        protocol_version: u16,
        operation: OperationTransfer,
        body: T,
    },
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceResponseEnvelope {
    protocol_version: u16,
    ok: bool,
    body: Option<Value>,
    error: Option<String>,
}

fn current_image() -> Result<TrustedExecutable, HelperError> {
    let helper = crate::client::trust::current_helper()?;
    if is_packaged_msix_process() || !is_readonly_service_helper(&helper) {
        return Err(HelperError);
    }
    Ok(helper)
}

pub(crate) fn install_service(sid: &str) -> i32 {
    let mut stage = ServiceInstallStep::Verify;
    let Ok(helper) = current_image() else {
        return stage as i32;
    };
    match install_readonly_service_with_progress(&helper, sid, |step| stage = step) {
        Ok(()) => 0,
        Err(ElevationError::TimedOut) => 75,
        Err(_) => stage as i32,
    }
}
pub(crate) fn uninstall_service() -> Result<(), ElevationError> {
    let _helper = current_image().map_err(|_| ElevationError::Unavailable)?;
    uninstall_readonly_service()
}

pub(crate) fn run_service() -> Result<(), HelperError> {
    run_windows_service_dispatcher(serve).map_err(|_| HelperError)
}

fn serve(stop: &AtomicBool, ready: fn() -> Result<(), u32>) -> Result<(), u32> {
    // ERROR_ACCESS_DENIED covers failed identity, signature, and configuration checks.
    let helper = current_image().map_err(|_| 5u32)?;
    if !LogonIdentity::current().is_ok_and(|id| id.account_sid() == "S-1-5-18") {
        return Err(5);
    }
    let signer = executable_signer_cert_der(helper.path()).ok_or(5u32)?;
    let (sid, path) = read_readonly_service_config().ok_or(5u32)?;
    if std::fs::canonicalize(path).ok().as_deref() != Some(helper.path()) {
        return Err(5);
    }
    allow_service_identity_query(&sid).map_err(|_| 5u32)?;
    let win32_error = |error: std::io::Error| error.raw_os_error().unwrap_or(1) as u32;
    let pipe = LocalPipe::create_service(READONLY_SERVICE_PIPE, &sid).map_err(win32_error)?;
    let inflight = Arc::new(AtomicUsize::new(0));
    ready()?;
    while !stop.load(Ordering::Acquire) {
        if !pipe.poll_connected().map_err(win32_error)? {
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        // Re-verify the persisted authorization on every connection so an account switch or
        // uninstall never allows a stale service process to continue serving the previous SID.
        let still_authorized =
            read_readonly_service_config().is_some_and(|(live_sid, live_path)| {
                live_sid == sid
                    && std::fs::canonicalize(live_path).ok().as_deref() == Some(helper.path())
            });
        if !still_authorized {
            pipe.disconnect();
            break;
        }
        let peer_ok = pipe
            .peer_process_id()
            .is_ok_and(|pid| verify_peer_bounded(pid, &sid, &signer, &pipe, stop, &inflight));
        if peer_ok {
            let _ = handle_request(&pipe, stop, &inflight);
        }
        pipe.disconnect();
    }
    Ok(())
}

fn verify_peer_bounded(
    pid: u32,
    sid: &str,
    signer: &[u8],
    pipe: &LocalPipe,
    stop: &AtomicBool,
    inflight: &Arc<AtomicUsize>,
) -> bool {
    let Some(guard) = InflightGuard::try_acquire(inflight) else {
        return false;
    };
    let (tx, rx) = mpsc::sync_channel(1);
    let sid = sid.to_owned();
    let signer = signer.to_vec();
    if thread::Builder::new()
        .name("spaceprune-peer-verify".into())
        .spawn(move || {
            let _guard = guard;
            let ok = verify_process_peer(pid, &sid, Some(&signer), None);
            let _ = tx.send(ok);
        })
        .is_err()
    {
        return false;
    }
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(ok) => return ok,
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::Acquire)
                    || !pipe.is_connected()
                    || Instant::now() >= deadline
                {
                    return false;
                }
            }
        }
    }
}

fn handle_request(
    pipe: &LocalPipe,
    stop: &AtomicBool,
    inflight: &Arc<AtomicUsize>,
) -> Result<(), HelperError> {
    let expires = Instant::now() + CONNECT_TIMEOUT;
    let stopped = || stop.load(Ordering::Acquire) || !pipe.is_connected();
    let envelope: ServiceRequestEnvelope = read_frame(pipe, REQUEST_FRAME_LIMIT, || {
        stopped() || Instant::now() >= expires
    })
    .map_err(|_| HelperError)?;
    match envelope {
        ServiceRequestEnvelope::Ping {
            protocol_version: SERVICE_PROTOCOL_VERSION,
        } => {
            let pong = ServiceResponseEnvelope {
                protocol_version: SERVICE_PROTOCOL_VERSION,
                ok: true,
                body: None,
                error: None,
            };
            write_frame(pipe, &pong, HEADROOM, || {
                stopped() || Instant::now() >= expires
            })
            .map_err(|_| HelperError)?;
        }
        ServiceRequestEnvelope::Request {
            protocol_version: SERVICE_PROTOCOL_VERSION,
            operation,
            body,
        } => {
            handle_payload(pipe, stop, inflight, operation, body)?;
        }
        _ => return Err(HelperError),
    }
    // DisconnectNamedPipe discards unread output. Closing the client endpoint acknowledges receipt.
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    while !stopped() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn handle_payload(
    pipe: &LocalPipe,
    stop: &AtomicBool,
    inflight: &Arc<AtomicUsize>,
    transfer: OperationTransfer,
    body: Value,
) -> Result<(), HelperError> {
    let operation =
        OperationContext::from_transfer(&transfer, REQUEST_LIFETIME, ResourceBudget::workflow())
            .map_err(|_| HelperError)?;
    let guard = InflightGuard::try_acquire(inflight).ok_or(HelperError)?;
    let (tx, rx) = mpsc::sync_channel(1);
    let worker_op = operation.clone();
    thread::Builder::new()
        .name("spaceprune-service-worker".into())
        .spawn(move || {
            let _guard = guard;
            let outcome = crate::worker::execute_authenticated_payload(&body, &worker_op);
            let _ = tx.send(outcome);
        })
        .map_err(|_| HelperError)?;
    let result = loop {
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(outcome) => break outcome,
            Err(mpsc::RecvTimeoutError::Disconnected) => break Err(HelperError),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::Acquire)
                    || !pipe.is_connected()
                    || operation.check().is_err()
                {
                    operation.cancellation.cancel();
                    // Allow cooperative cancellation a brief bounded grace window, then release
                    // the listener so stalled filesystem I/O cannot block shutdown or new requests.
                    let _ = rx.recv_timeout(CANCEL_GRACE);
                    return Err(HelperError);
                }
            }
        }
    };
    let budget = RESPONSE_LIMIT.min(operation.budget.output_bytes);
    let result = result.and_then(|body| {
        framing::payload_fits(&body, budget)
            .then_some(body)
            .ok_or(HelperError)
    });
    let response = ServiceResponseEnvelope {
        protocol_version: SERVICE_PROTOCOL_VERSION,
        ok: result.is_ok(),
        error: result.as_ref().err().map(|_| "invalid-request".into()),
        body: result.ok(),
    };
    write_frame(pipe, &response, budget + HEADROOM, || {
        stop.load(Ordering::Acquire) || operation.check().is_err()
    })
    .map_err(|_| HelperError)
}

pub(crate) struct ServiceConnection {
    expected_helper: PathBuf,
    alive: bool,
}
impl ServiceConnection {
    pub(crate) fn try_connect(
        expected_helper: &Path,
        operation: &OperationContext,
        request_context: &OperationContext,
    ) -> Option<Self> {
        operation.check().ok()?;
        request_context.check().ok()?;
        let self_exe = std::env::current_exe().ok()?;
        if is_packaged_msix_process()
            || !is_admin_protected_executable(&self_exe)
            || query_readonly_service_status(Some(expected_helper), Some(&current_user_sid().ok()?))
                .state
                != ReadonlyServiceState::Running
        {
            return None;
        }
        let signer = executable_signer_cert_der(expected_helper)?;
        if executable_signer_cert_der(&self_exe).as_ref() != Some(&signer) {
            return None;
        }
        let session = Self {
            expected_helper: expected_helper.to_owned(),
            alive: true,
        };
        // Wait for a busy pipe up to the tighter of the parent operation and prepared request
        // deadlines/cancellations so an in-progress scan does not make a healthy service appear
        // unavailable while never outliving the prepared request; once connected, apply
        // CONNECT_TIMEOUT to the Ping/Pong handshake itself.
        let mut bounded_wait = operation.child(
            request_context
                .deadline
                .saturating_duration_since(Instant::now()),
        );
        bounded_wait.budget = bounded_wait.budget.restricted(request_context.budget);
        let pipe = session.connect(|| {
            bounded_wait.check().is_err() || request_context.cancellation.is_cancelled()
        })?;
        let bounded = bounded_wait.child(CONNECT_TIMEOUT);
        let stopped = || bounded.check().is_err() || request_context.cancellation.is_cancelled();
        write_frame(
            &pipe,
            &ServiceRequestEnvelope::<Value>::Ping {
                protocol_version: SERVICE_PROTOCOL_VERSION,
            },
            HEADROOM,
            stopped,
        )
        .ok()?;
        let response: ServiceResponseEnvelope = read_frame(&pipe, HEADROOM, stopped).ok()?;
        (response.protocol_version == SERVICE_PROTOCOL_VERSION
            && response.ok
            && response.body.is_none()
            && response.error.is_none()
            && !stopped())
        .then_some(session)
    }

    fn connect(&self, stopped: impl Fn() -> bool) -> Option<LocalPipe> {
        // Respect the caller's operation deadline (`stopped`) across ERROR_PIPE_BUSY retries so a
        // healthy busy service running a multi-second scan does not trigger spurious UAC fallback.
        while !stopped() {
            match LocalPipe::connect_service(READONLY_SERVICE_PIPE) {
                Ok(pipe) => {
                    return verify_process_peer(
                        pipe.peer_process_id().ok()?,
                        "S-1-5-18",
                        None,
                        Some(&self.expected_helper),
                    )
                    .then_some(pipe);
                }
                // ERROR_PIPE_BUSY while another request is finishing.
                Err(error) if error.raw_os_error() == Some(231) => {
                    thread::sleep(Duration::from_millis(10))
                }
                Err(_) => break,
            }
        }
        None
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive
            && current_user_sid().is_ok_and(|sid| {
                query_readonly_service_status(Some(&self.expected_helper), Some(&sid)).state
                    == ReadonlyServiceState::Running
            })
    }

    pub(crate) fn connect_lost(&self) -> bool {
        !self.alive
    }

    fn exchange<T: DeserializeOwned>(
        &mut self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<T, ExchangeError> {
        let result = exchange_request(request, operation, |stopped| self.connect(stopped));
        if matches!(result, Err(ExchangeError::ConnectLost)) {
            self.alive = false;
        }
        result
    }
    pub(crate) fn measure(
        &mut self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<crate::ResponseOutcome, ExchangeError> {
        let response: crate::HelperResponse = self.exchange(request, operation)?;
        if response.operation != operation.identity() {
            return Err(ExchangeError::Outcome(PermissionOutcome::HelperUntrusted));
        }
        crate::validate_response(response, &request.source_id, &request.nonce)
            .map_err(|_| ExchangeError::Outcome(PermissionOutcome::PolicyBlocked))
    }
    pub(crate) fn scan<T: serde::de::DeserializeOwned>(
        &mut self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<(T, bool), ExchangeError> {
        let response: crate::TaskScanResponse<T> = self.exchange(request, operation)?;
        if response.schema_version != crate::REQUEST_SCHEMA_VERSION
            || response.operation != operation.identity()
            || response.source_id != request.source_id
            || response.nonce != request.nonce
        {
            return Err(ExchangeError::Outcome(PermissionOutcome::HelperUntrusted));
        }
        response
            .result
            .map(|result| (result, response.cancelled))
            .map_err(|_| ExchangeError::Outcome(PermissionOutcome::AuthorizationUnavailable))
    }
}

fn exchange_request<T: DeserializeOwned>(
    request: &PreparedRequest,
    operation: &OperationContext,
    connect: impl FnOnce(&dyn Fn() -> bool) -> Option<LocalPipe>,
) -> Result<T, ExchangeError> {
    let mut bounded = operation.child(
        request
            .context
            .deadline
            .saturating_duration_since(Instant::now()),
    );
    bounded.budget = bounded.budget.restricted(request.context.budget);
    let stopped = || bounded.check().is_err() || request.context.cancellation.is_cancelled();
    let failure = || {
        if request.context.cancellation.is_cancelled() {
            return PermissionOutcome::Cancelled;
        }
        match bounded.check().err().map(|e| e.kind()) {
            Some(std::io::ErrorKind::Interrupted) => PermissionOutcome::Cancelled,
            Some(std::io::ErrorKind::TimedOut) => PermissionOutcome::TimedOut,
            _ => PermissionOutcome::AuthorizationUnavailable,
        }
    };
    let pipe = connect(&stopped).ok_or_else(|| match failure() {
        PermissionOutcome::AuthorizationUnavailable => ExchangeError::ConnectLost,
        other => ExchangeError::Outcome(other),
    })?;
    let envelope = ServiceRequestEnvelope::Request {
        protocol_version: SERVICE_PROTOCOL_VERSION,
        operation: bounded
            .transfer()
            .map_err(|_| ExchangeError::Outcome(failure()))?,
        body: &request.descriptor,
    };
    let is_disconnect = |error: &std::io::Error| {
        matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::NotConnected
        ) || matches!(error.raw_os_error(), Some(109 | 232 | 233))
    };
    let map_io_error = |error: std::io::Error| match failure() {
        PermissionOutcome::AuthorizationUnavailable if is_disconnect(&error) => {
            ExchangeError::ConnectLost
        }
        other => ExchangeError::Outcome(other),
    };
    write_frame(&pipe, &envelope, REQUEST_FRAME_LIMIT, stopped).map_err(map_io_error)?;
    let response: ServiceResponseEnvelope = read_frame(
        &pipe,
        RESPONSE_LIMIT.min(bounded.budget.output_bytes) + HEADROOM,
        stopped,
    )
    .map_err(map_io_error)?;
    drop(pipe);
    if stopped() {
        return Err(ExchangeError::Outcome(failure()));
    }
    if response.protocol_version != SERVICE_PROTOCOL_VERSION
        || !response.ok
        || response.error.is_some()
    {
        return Err(ExchangeError::Outcome(
            PermissionOutcome::AuthorizationUnavailable,
        ));
    }
    let body = response
        .body
        .ok_or(ExchangeError::Outcome(PermissionOutcome::HelperUntrusted))?;
    if !framing::payload_fits(&body, RESPONSE_LIMIT.min(bounded.budget.output_bytes)) {
        return Err(ExchangeError::Outcome(PermissionOutcome::HelperUntrusted));
    }
    serde_json::from_value(body)
        .map_err(|_| ExchangeError::Outcome(PermissionOutcome::HelperUntrusted))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn connected_reader_measures_a_scoped_fixture_with_bound_identity() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("keep.txt"), b"hello").unwrap();
        let operation = OperationContext::default().child(Duration::from_secs(10));
        let request = PreparedRequest::create_navigation_boundary(
            "navigation-boundary-0123456789abcdef0123456789abcdef",
            directory.path(),
        )
        .unwrap()
        .with_operation(&operation)
        .unwrap();
        let name = format!(r"\\.\pipe\SpacePrune.service-test.{}", std::process::id());
        let server = LocalPipe::create(&name).unwrap();
        let client = LocalPipe::connect_service(&name).unwrap();
        assert!(server.poll_connected().unwrap());
        let inflight = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            let reply = scope.spawn(|| {
                handle_request(&server, &AtomicBool::new(false), &inflight).unwrap();
                server.disconnect();
            });
            let response: crate::HelperResponse =
                exchange_request(&request, &operation, |_| Some(client))
                    .ok()
                    .unwrap();
            assert_eq!(response.operation, operation.identity());
            assert!(matches!(
                crate::validate_response(response, &request.source_id, &request.nonce),
                Ok(crate::ResponseOutcome::Measured {
                    logical_bytes: 5,
                    ..
                })
            ));
            reply.join().unwrap();
        });
        assert_eq!(
            std::fs::read(directory.path().join("keep.txt")).unwrap(),
            b"hello"
        );
    }
    #[test]
    fn cancelling_prepared_request_closes_the_active_pipe() {
        let root = tempfile::tempdir().unwrap();
        let operation = OperationContext::default().child(Duration::from_secs(10));
        let request = PreparedRequest::create_navigation_boundary(
            "navigation-boundary-0123456789abcdef0123456789abcdef",
            root.path(),
        )
        .unwrap()
        .with_operation(&operation)
        .unwrap();
        let name = format!(r"\\.\pipe\SpacePrune.cancel-test.{}", std::process::id());
        let server = LocalPipe::create(&name).unwrap();
        let client = LocalPipe::connect_service(&name).unwrap();
        assert!(server.poll_connected().unwrap());
        thread::scope(|scope| {
            let exchange =
                scope.spawn(|| exchange_request::<Value>(&request, &operation, |_| Some(client)));
            let _: ServiceRequestEnvelope =
                read_frame(&server, REQUEST_FRAME_LIMIT, || operation.check().is_err()).unwrap();
            request.cancel().unwrap();
            assert!(matches!(
                exchange.join().unwrap(),
                Err(ExchangeError::Outcome(PermissionOutcome::Cancelled))
            ));
            assert!(operation.check().is_ok());
            assert!(!server.is_connected());
        });
    }

    #[test]
    fn connect_loss_before_send_distinguishes_fallback_from_cancellation() {
        let root = tempfile::tempdir().unwrap();
        let operation = OperationContext::default().child(Duration::from_secs(10));
        let request = PreparedRequest::create_navigation_boundary(
            "navigation-boundary-0123456789abcdef0123456789abcdef",
            root.path(),
        )
        .unwrap()
        .with_operation(&operation)
        .unwrap();
        assert!(matches!(
            exchange_request::<Value>(&request, &operation, |_| None),
            Err(ExchangeError::ConnectLost)
        ));
    }

    #[test]
    fn disconnect_mid_exchange_triggers_connect_lost_fallback() {
        let root = tempfile::tempdir().unwrap();
        let operation = OperationContext::default().child(Duration::from_secs(10));
        let request = PreparedRequest::create_navigation_boundary(
            "navigation-boundary-0123456789abcdef0123456789abcdef",
            root.path(),
        )
        .unwrap()
        .with_operation(&operation)
        .unwrap();
        let name = format!(r"\\.\pipe\SpacePrune.drop-test.{}", std::process::id());
        let server = LocalPipe::create(&name).unwrap();
        let client = LocalPipe::connect_service(&name).unwrap();
        assert!(server.poll_connected().unwrap());
        thread::scope(|scope| {
            let exchange =
                scope.spawn(|| exchange_request::<Value>(&request, &operation, |_| Some(client)));
            let _: ServiceRequestEnvelope =
                read_frame(&server, REQUEST_FRAME_LIMIT, || operation.check().is_err()).unwrap();
            server.disconnect();
            assert!(matches!(
                exchange.join().unwrap(),
                Err(ExchangeError::ConnectLost)
            ));
        });
    }

    #[test]
    fn ping_checks_protocol_before_releasing_the_listener() {
        let name = format!(r"\\.\pipe\SpacePrune.ping-test.{}", std::process::id());
        let server = LocalPipe::create(&name).unwrap();
        let inflight = Arc::new(AtomicUsize::new(0));
        for version in [SERVICE_PROTOCOL_VERSION + 1, SERVICE_PROTOCOL_VERSION] {
            assert!(!server.poll_connected().unwrap());
            let client = LocalPipe::connect_service(&name).unwrap();
            assert!(server.poll_connected().unwrap());
            let stop = AtomicBool::new(false);
            thread::scope(|scope| {
                let service = scope.spawn(|| {
                    let result = handle_request(&server, &stop, &inflight);
                    server.disconnect();
                    result
                });
                let deadline = Instant::now() + CONNECT_TIMEOUT;
                let stopped = || Instant::now() >= deadline;
                write_frame(
                    &client,
                    &ServiceRequestEnvelope::<Value>::Ping {
                        protocol_version: version,
                    },
                    HEADROOM,
                    stopped,
                )
                .unwrap();
                let response = read_frame::<ServiceResponseEnvelope>(&client, HEADROOM, stopped);
                drop(client);
                if version == SERVICE_PROTOCOL_VERSION {
                    let response = response.unwrap();
                    assert!(
                        response.ok
                            && response.protocol_version == version
                            && response.body.is_none()
                    );
                    assert!(service.join().unwrap().is_ok());
                } else {
                    assert!(response.is_err());
                    assert!(service.join().unwrap().is_err());
                }
            });
        }
    }

    #[test]
    fn envelopes_reject_unrecognized_fields() {
        let operation = OperationContext::default().transfer().unwrap();
        let value = serde_json::json!({"kind":"request","protocol_version":1,"operation":operation,"body":{},"extra":true});
        assert!(serde_json::from_value::<ServiceRequestEnvelope>(value).is_err());
        let value =
            serde_json::json!({"protocol_version":1,"ok":true,"body":{},"error":null,"extra":true});
        assert!(serde_json::from_value::<ServiceResponseEnvelope>(value).is_err());
    }
}
