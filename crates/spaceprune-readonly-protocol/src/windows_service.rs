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
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const SERVICE_PROTOCOL_VERSION: u16 = 1;
const RESPONSE_LIMIT: usize = 64 * 1024 * 1024;
const HEADROOM: usize = 64 * 1024;
const REQUEST_FRAME_LIMIT: usize = MAX_REQUEST_BYTES + HEADROOM;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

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

pub(crate) fn install_service(sid: &str) -> Result<(), ElevationError> {
    install_readonly_service(
        &current_image().map_err(|_| ElevationError::Unavailable)?,
        sid,
    )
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
    ready()?;
    while !stop.load(Ordering::Acquire) {
        if !pipe.poll_connected().map_err(win32_error)? {
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        if pipe
            .peer_process_id()
            .is_ok_and(|pid| verify_process_peer(pid, &sid, Some(&signer), None))
        {
            let _ = handle_request(&pipe, stop);
        }
        pipe.disconnect();
    }
    Ok(())
}

fn handle_request(pipe: &LocalPipe, stop: &AtomicBool) -> Result<(), HelperError> {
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
            handle_payload(pipe, stop, operation, body)?;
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
    transfer: OperationTransfer,
    body: Value,
) -> Result<(), HelperError> {
    let operation =
        OperationContext::from_transfer(&transfer, REQUEST_LIFETIME, ResourceBudget::workflow())
            .map_err(|_| HelperError)?;
    let result = thread::scope(|scope| {
        let worker =
            scope.spawn(|| crate::worker::execute_authenticated_payload(&body, &operation));
        while !worker.is_finished() {
            if stop.load(Ordering::Acquire) || !pipe.is_connected() || operation.check().is_err() {
                operation.cancellation.cancel();
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        worker.join().map_err(|_| HelperError)?
    });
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
}
impl ServiceConnection {
    pub(crate) fn try_connect(
        expected_helper: &Path,
        operation: &OperationContext,
    ) -> Option<Self> {
        operation.check().ok()?;
        if is_packaged_msix_process()
            || query_readonly_service_status(Some(expected_helper), Some(&current_user_sid().ok()?))
                .state
                != ReadonlyServiceState::Running
        {
            return None;
        }
        let signer = executable_signer_cert_der(expected_helper)?;
        if executable_signer_cert_der(&std::env::current_exe().ok()?).as_ref() != Some(&signer) {
            return None;
        }
        let session = Self {
            expected_helper: expected_helper.to_owned(),
        };
        let bounded = operation.child(CONNECT_TIMEOUT);
        let stopped = || bounded.check().is_err();
        let pipe = session.connect(stopped)?;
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
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        while !stopped() && Instant::now() < deadline {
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
        current_user_sid().is_ok_and(|sid| {
            query_readonly_service_status(Some(&self.expected_helper), Some(&sid)).state
                == ReadonlyServiceState::Running
        })
    }

    fn exchange<T: DeserializeOwned>(
        &self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<T, PermissionOutcome> {
        exchange_request(request, operation, |stopped| self.connect(stopped))
    }
    pub(crate) fn measure(
        &mut self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<crate::ResponseOutcome, PermissionOutcome> {
        let response: crate::HelperResponse = self.exchange(request, operation)?;
        if response.operation != operation.identity() {
            return Err(PermissionOutcome::HelperUntrusted);
        }
        crate::validate_response(response, &request.source_id, &request.nonce)
            .map_err(|_| PermissionOutcome::PolicyBlocked)
    }
    pub(crate) fn scan<T: serde::de::DeserializeOwned>(
        &mut self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<(T, bool), PermissionOutcome> {
        let response: crate::TaskScanResponse<T> = self.exchange(request, operation)?;
        if response.schema_version != crate::REQUEST_SCHEMA_VERSION
            || response.operation != operation.identity()
            || response.source_id != request.source_id
            || response.nonce != request.nonce
        {
            return Err(PermissionOutcome::HelperUntrusted);
        }
        response
            .result
            .map(|result| (result, response.cancelled))
            .map_err(|_| PermissionOutcome::AuthorizationUnavailable)
    }
}

fn exchange_request<T: DeserializeOwned>(
    request: &PreparedRequest,
    operation: &OperationContext,
    connect: impl FnOnce(&dyn Fn() -> bool) -> Option<LocalPipe>,
) -> Result<T, PermissionOutcome> {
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
    let pipe = connect(&stopped).ok_or_else(failure)?;
    let envelope = ServiceRequestEnvelope::Request {
        protocol_version: SERVICE_PROTOCOL_VERSION,
        operation: bounded.transfer().map_err(|_| failure())?,
        body: &request.descriptor,
    };
    write_frame(&pipe, &envelope, REQUEST_FRAME_LIMIT, stopped).map_err(|_| failure())?;
    let response: ServiceResponseEnvelope = read_frame(
        &pipe,
        RESPONSE_LIMIT.min(bounded.budget.output_bytes) + HEADROOM,
        stopped,
    )
    .map_err(|_| failure())?;
    drop(pipe);
    if stopped() {
        return Err(failure());
    }
    if response.protocol_version != SERVICE_PROTOCOL_VERSION
        || !response.ok
        || response.error.is_some()
    {
        return Err(PermissionOutcome::AuthorizationUnavailable);
    }
    let body = response.body.ok_or(PermissionOutcome::HelperUntrusted)?;
    if !framing::payload_fits(&body, RESPONSE_LIMIT.min(bounded.budget.output_bytes)) {
        return Err(PermissionOutcome::HelperUntrusted);
    }
    serde_json::from_value(body).map_err(|_| PermissionOutcome::HelperUntrusted)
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
        thread::scope(|scope| {
            let reply = scope.spawn(|| {
                handle_request(&server, &AtomicBool::new(false)).unwrap();
                server.disconnect();
            });
            let response: crate::HelperResponse =
                exchange_request(&request, &operation, |_| Some(client)).unwrap();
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
            assert_eq!(exchange.join().unwrap(), Err(PermissionOutcome::Cancelled));
            assert!(operation.check().is_ok());
            assert!(!server.is_connected());
        });
    }

    #[test]
    fn ping_checks_protocol_before_releasing_the_listener() {
        let name = format!(r"\\.\pipe\SpacePrune.ping-test.{}", std::process::id());
        let server = LocalPipe::create(&name).unwrap();
        for version in [SERVICE_PROTOCOL_VERSION + 1, SERVICE_PROTOCOL_VERSION] {
            assert!(!server.poll_connected().unwrap());
            let client = LocalPipe::connect_service(&name).unwrap();
            assert!(server.poll_connected().unwrap());
            let stop = AtomicBool::new(false);
            thread::scope(|scope| {
                let service = scope.spawn(|| {
                    let result = handle_request(&server, &stop);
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
