use crate::{PreparedRequest, ResponseOutcome, mailbox::Mailbox};
use spaceprune_access::{Interaction, OperationContext, PermissionOutcome};
use spaceprune_windows_elevation::{ElevatedExitStatus, ElevationError};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

pub(super) struct MailboxConnection {
    mailbox: Mailbox,
    closed: Option<Result<(), PermissionOutcome>>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<ElevatedExitStatus, ElevationError>>>,
}

impl MailboxConnection {
    pub(super) fn start(
        operation: &OperationContext,
        request_context: &OperationContext,
    ) -> Result<Self, PermissionOutcome> {
        super::super::check(operation)?;
        super::super::check(request_context)?;
        if operation.interaction == Interaction::NonInteractive
            && !spaceprune_windows_elevation::is_elevated()
        {
            return Err(PermissionOutcome::NeedsAuthorization);
        }
        let image = super::super::trust::prepare_helper(operation)?;
        super::super::check(operation)?;
        super::super::check(request_context)?;
        let mailbox = Mailbox::create(operation).map_err(|_| PermissionOutcome::PolicyBlocked)?;
        super::super::check(operation)?;
        super::super::check(request_context)?;
        let arguments = mailbox.arguments();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&cancelled);
        let worker = std::thread::spawn(move || {
            spaceprune_windows_elevation::run_elevated_and_wait(
                image.path(),
                &arguments,
                Duration::from_secs(24 * 60 * 60),
                &stopped,
            )
        });
        let mut connection = Self {
            mailbox,
            closed: None,
            cancelled,
            worker: Some(worker),
        };
        if connection.wait_for(operation, Some(request_context))? != "0" {
            return Err(PermissionOutcome::HelperOutdated);
        }
        Ok(connection)
    }

    pub(super) fn is_alive(&mut self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
    }

    pub(super) fn send(
        &mut self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<(), PermissionOutcome> {
        super::super::check(operation)?;
        self.mailbox
            .send(request)
            .map_err(|_| PermissionOutcome::PolicyBlocked)
    }

    pub(super) fn wait(
        &mut self,
        operation: &OperationContext,
    ) -> Result<String, PermissionOutcome> {
        self.wait_for(operation, None)
    }

    fn wait_for(
        &mut self,
        operation: &OperationContext,
        request_context: Option<&OperationContext>,
    ) -> Result<String, PermissionOutcome> {
        loop {
            super::super::check(operation)?;
            if let Some(request_context) = request_context {
                super::super::check(request_context)?;
            }
            if let Some(code) = self
                .mailbox
                .poll()
                .map_err(|_| PermissionOutcome::AuthorizationUnavailable)?
            {
                return Ok(code.to_string());
            }
            if !self.is_alive() {
                let result = self
                    .worker
                    .take()
                    .ok_or(PermissionOutcome::AuthorizationUnavailable)
                    .and_then(|worker| {
                        worker
                            .join()
                            .map_err(|_| PermissionOutcome::AuthorizationUnavailable)
                    });
                self.closed = Some(
                    result
                        .as_ref()
                        .map_err(|failure| *failure)
                        .and_then(shutdown_result),
                );
                return Err(match result? {
                    Err(ElevationError::UserDenied) => PermissionOutcome::Denied,
                    Err(ElevationError::Cancelled) => PermissionOutcome::Cancelled,
                    Err(ElevationError::TimedOut) => PermissionOutcome::TimedOut,
                    Ok(status) if status.code() == Some(64) => PermissionOutcome::HelperOutdated,
                    _ => PermissionOutcome::AuthorizationUnavailable,
                });
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    pub(super) fn close(&mut self) -> Result<(), PermissionOutcome> {
        if let Some(result) = self.closed {
            return result;
        }
        let revoked = self
            .mailbox
            .close()
            .map_err(|_| PermissionOutcome::AuthorizationUnavailable);
        self.cancelled.store(true, Ordering::Release);
        let result = self.worker.take().map_or(Ok(()), |worker| {
            worker
                .join()
                .map_err(|_| PermissionOutcome::AuthorizationUnavailable)
                .and_then(|result| shutdown_result(&result))
        });
        let result = result.and(revoked);
        self.closed = Some(result);
        result
    }
}

fn shutdown_result(
    result: &Result<ElevatedExitStatus, ElevationError>,
) -> Result<(), PermissionOutcome> {
    match result {
        Ok(_)
        | Err(ElevationError::Cancelled | ElevationError::UserDenied | ElevationError::TimedOut) => {
            Ok(())
        }
        Err(_) => Err(PermissionOutcome::AuthorizationUnavailable),
    }
}
impl Drop for MailboxConnection {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

pub(super) enum Connection {
    Service(crate::windows_service::ServiceConnection),
    Mailbox(MailboxConnection),
}
impl Connection {
    pub(super) fn start(
        operation: &OperationContext,
        request_context: &OperationContext,
        prefer_service: bool,
    ) -> Result<Self, PermissionOutcome> {
        super::super::check(operation)?;
        super::super::check(request_context)?;
        if prefer_service
            && !spaceprune_windows_elevation::is_packaged_msix_process()
            && let Ok(image) = super::super::trust::trusted_helper(operation)
            && let Some(service) = crate::windows_service::ServiceConnection::try_connect(
                image.path(),
                operation,
                request_context,
            )
        {
            return Ok(Self::Service(service));
        }
        super::super::check(operation)?;
        super::super::check(request_context)?;
        MailboxConnection::start(operation, request_context).map(Self::Mailbox)
    }
    pub(super) fn is_alive(&mut self) -> bool {
        match self {
            Self::Service(c) => c.is_alive(),
            Self::Mailbox(c) => c.is_alive(),
        }
    }
    pub(super) fn is_service(&self) -> bool {
        matches!(self, Self::Service(_))
    }
    pub(super) fn service_connect_lost(&self) -> bool {
        matches!(self, Self::Service(c) if c.connect_lost())
    }
    pub(super) fn close(&mut self) -> Result<(), PermissionOutcome> {
        match self {
            Self::Service(_) => Ok(()),
            Self::Mailbox(c) => c.close(),
        }
    }
    pub(super) fn measure(
        &mut self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<ResponseOutcome, PermissionOutcome> {
        match self {
            Self::Service(c) => c.measure(request, operation).map_err(|error| match error {
                crate::windows_service::ExchangeError::ConnectLost => {
                    PermissionOutcome::AuthorizationUnavailable
                }
                crate::windows_service::ExchangeError::Outcome(outcome) => outcome,
            }),
            Self::Mailbox(c) => c.measure(request, operation),
        }
    }
    pub(super) fn scan<T: serde::de::DeserializeOwned + Send>(
        &mut self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<(T, bool), PermissionOutcome> {
        match self {
            Self::Service(c) => c.scan(request, operation).map_err(|error| match error {
                crate::windows_service::ExchangeError::ConnectLost => {
                    PermissionOutcome::AuthorizationUnavailable
                }
                crate::windows_service::ExchangeError::Outcome(outcome) => outcome,
            }),
            Self::Mailbox(c) => c.scan(request, operation),
        }
    }
}
impl MailboxConnection {
    pub(super) fn measure(
        &mut self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<ResponseOutcome, PermissionOutcome> {
        self.send(request, operation)?;
        if self.wait(operation)?.trim_end() != "0" {
            return Err(PermissionOutcome::AuthorizationUnavailable);
        }
        request
            .receive_response_with_operation(operation)
            .map_err(|_| {
                super::super::check(operation)
                    .err()
                    .unwrap_or(PermissionOutcome::AuthorizationUnavailable)
            })
    }

    pub(super) fn scan<T: serde::de::DeserializeOwned + Send>(
        &mut self,
        request: &PreparedRequest,
        operation: &OperationContext,
    ) -> Result<(T, bool), PermissionOutcome> {
        self.send(request, operation)?;
        let stopped = operation.cancellation.child();
        std::thread::scope(|scope| {
            let response = scope.spawn(|| request.receive_task::<T>(stopped.signal()));
            let acknowledgement = self.wait(operation);
            if !matches!(&acknowledgement, Ok(line) if line.trim_end() == "0") {
                let _ = request.cancel();
                stopped.cancel();
            }
            let result = response.join();
            super::super::check(operation)?;
            if acknowledgement?.trim_end() != "0" {
                return Err(PermissionOutcome::AuthorizationUnavailable);
            }
            result
                .map_err(|_| PermissionOutcome::AuthorizationUnavailable)?
                .map_err(|_| PermissionOutcome::AuthorizationUnavailable)
        })
    }
}
