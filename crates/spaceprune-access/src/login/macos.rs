//! The caller's security/Quartz session is the boundary; another console user's UID is not.
#![allow(unsafe_code)]

use super::{LoginRevocation, NativeBinding};
use crate::{Interaction, OperationContext, PermissionOutcome};
use block2::RcBlock;
use core_foundation::{
    base::{CFGetTypeID, TCFType},
    boolean::{CFBoolean, CFBooleanGetTypeID, CFBooleanRef},
    dictionary::{CFDictionary, CFDictionaryGetValue, CFDictionaryRef},
    runloop::{
        CFRunLoop, CFRunLoopSource, CFRunLoopSourceContext, CFRunLoopSourceCreate,
        kCFRunLoopDefaultMode,
    },
    string::CFString,
};
use objc2::rc::autoreleasepool;
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceSessionDidResignActiveNotification, NSWorkspaceWillPowerOffNotification,
};
use std::{
    fs::{File, OpenOptions},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const ROOT_SESSION: u32 = 0x0001;
const GRAPHICS: u32 = 0x0010;
const TTY: u32 = 0x0020;

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SessionGetInfo(requested: u32, session: *mut u32, attributes: *mut u32) -> i32;
}
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
}

#[derive(Clone, Copy)]
struct Session {
    id: u32,
    attributes: u32,
}
impl Session {
    fn current() -> Result<Self, PermissionOutcome> {
        let mut session = Self {
            id: 0,
            attributes: 0,
        };
        // SAFETY: The public Security API fills the two correctly sized outputs for this caller.
        if unsafe { SessionGetInfo(u32::MAX, &raw mut session.id, &raw mut session.attributes) }
            != 0
        {
            return Err(PermissionOutcome::AuthorizationUnavailable);
        }
        Ok(session)
    }
}

pub(super) fn bind(
    operation: &OperationContext,
    revocation: LoginRevocation,
) -> Result<NativeBinding, PermissionOutcome> {
    let session = Session::current()?;
    let subject = format!(
        "macos-uid:{}:ruid:{}:audit-session:{}",
        rustix::process::geteuid().as_raw(),
        rustix::process::getuid().as_raw(),
        session.id
    );
    if session.attributes & ROOT_SESSION != 0 {
        return Ok(NativeBinding {
            subject: format!("{subject}:process:{}", std::process::id()),
            login_bound: false,
            _monitor: Box::new(()),
        });
    }
    let graphic = session.attributes & GRAPHICS != 0;
    let tty = if !graphic
        && operation.interaction == Interaction::Terminal
        && session.attributes & TTY != 0
    {
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/tty")
        {
            Ok(tty) => Some(tty),
            // A detached process can inherit sessionHasTTY without a controlling terminal.
            // Preserve its real audit-session binding; absence is not a live SSH connection.
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENXIO | libc::ENODEV)) => None,
            Err(_) => return Err(PermissionOutcome::AuthorizationUnavailable),
        }
    } else {
        None
    };
    let monitor = Monitor::start(session, graphic, tty, operation, revocation)?;
    Ok(NativeBinding {
        subject,
        login_bound: true,
        _monitor: Box::new(monitor),
    })
}

fn graphics_active() -> Result<bool, PermissionOutcome> {
    // SAFETY: The retained dictionary describes this caller's Quartz session, not a global console UID.
    let raw = unsafe { CGSessionCopyCurrentDictionary() };
    if raw.is_null() {
        return Err(PermissionOutcome::AuthorizationUnavailable);
    }
    let dictionary = unsafe {
        CFDictionary::<*const std::ffi::c_void, *const std::ffi::c_void>::wrap_under_create_rule(
            raw,
        )
    };
    graphics_session_active(&dictionary)
}

fn graphics_session_active(dictionary: &CFDictionary) -> Result<bool, PermissionOutcome> {
    let value = |key: &str| {
        let key = CFString::new(key);
        // SAFETY: The dictionary owns its values and the CFString key lives through this lookup.
        let raw =
            unsafe { CFDictionaryGetValue(dictionary.as_concrete_TypeRef(), key.as_CFTypeRef()) };
        if raw.is_null() || unsafe { CFGetTypeID(raw) != CFBooleanGetTypeID() } {
            Err(PermissionOutcome::AuthorizationUnavailable)
        } else {
            Ok(bool::from(unsafe {
                CFBoolean::wrap_under_get_rule(raw as CFBooleanRef)
            }))
        }
    };
    // CGSession.h defines these keys as CFSTR macros, not exported symbols.
    // The on-console key's string contains "CGSSession", unlike its macro name.
    Ok(value("kCGSSessionOnConsoleKey")? && value("kCGSessionLoginDoneKey")?)
}

struct Monitor {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Monitor {
    fn start(
        session: Session,
        graphic: bool,
        tty: Option<File>,
        operation: &OperationContext,
        revocation: LoginRevocation,
    ) -> Result<Self, PermissionOutcome> {
        let foreground = operation.interaction != Interaction::NonInteractive;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let (ready, receiver) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("spaceprune-login-macos".into())
            .spawn(move || {
                autoreleasepool(|_| {
                    if graphic {
                        observe_graphics(session, foreground, &stopped, &revocation, ready);
                    } else {
                        if !same_session(session)
                            || tty.as_ref().is_some_and(|file| !tty_alive(file, 0))
                        {
                            let _ = ready.send(Err(PermissionOutcome::AuthorizationUnavailable));
                            return;
                        }
                        let _ = ready.send(Ok(()));
                        while !stopped.load(Ordering::Acquire) && !revocation.is_revoked() {
                            let alive = tty.as_ref().map_or_else(
                                || {
                                    thread::sleep(Duration::from_millis(100));
                                    true
                                },
                                |file| tty_alive(file, 100),
                            );
                            if !alive || !same_session(session) {
                                revocation.invalidate();
                                break;
                            }
                        }
                    }
                });
            })
            .map_err(|_| PermissionOutcome::AuthorizationUnavailable)?;
        let monitor = Self {
            stop,
            worker: Some(worker),
        };
        loop {
            operation.check().map_err(|error| {
                if error.kind() == std::io::ErrorKind::Interrupted {
                    PermissionOutcome::Cancelled
                } else {
                    PermissionOutcome::TimedOut
                }
            })?;
            match receiver.recv_timeout(Duration::from_millis(20)) {
                Ok(result) => {
                    result?;
                    return Ok(monitor);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return Err(PermissionOutcome::AuthorizationUnavailable),
            }
        }
    }
}
impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn same_session(original: Session) -> bool {
    Session::current().is_ok_and(|current| {
        current.id == original.id
            && current.attributes & ROOT_SESSION == 0
            && current.attributes & GRAPHICS == original.attributes & GRAPHICS
    })
}

fn tty_alive(tty: &File, timeout_ms: i32) -> bool {
    use std::os::fd::{FromRawFd, OwnedFd};
    let wait = Duration::from_millis(timeout_ms.max(0) as u64);
    let started = std::time::Instant::now();
    // SAFETY: kqueue returns a new owned descriptor. The filter observes only readiness;
    // unlike a read, EV_EOF also preserves pending terminal input.
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return false;
    }
    let queue = unsafe { OwnedFd::from_raw_fd(fd) };
    let watch = libc::kevent {
        ident: tty.as_raw_fd() as libc::uintptr_t,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: 0,
        data: 0,
        udata: ptr::null_mut(),
    };
    let mut event = watch;
    let timeout = libc::timespec {
        tv_sec: wait.as_secs() as _,
        tv_nsec: wait.subsec_nanos().into(),
    };
    // SAFETY: Both event vectors contain one initialized entry; the timeout is bounded.
    let count = unsafe { libc::kevent(queue.as_raw_fd(), &watch, 1, &mut event, 1, &timeout) };
    if count < 0 {
        return std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted;
    }
    if count > 0 && event.flags & (libc::EV_EOF | libc::EV_ERROR) != 0 {
        return false;
    }
    if count > 0 {
        thread::sleep(wait.saturating_sub(started.elapsed()));
    }
    true
}

fn observe_graphics(
    session: Session,
    foreground: bool,
    stop: &AtomicBool,
    revocation: &LoginRevocation,
    ready: mpsc::SyncSender<Result<(), PermissionOutcome>>,
) {
    let workspace = NSWorkspace::sharedWorkspace();
    let center = workspace.notificationCenter();
    let departed = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&departed);
    // NSWorkspace may post on an app thread. Only latch there; native teardown runs on this monitor.
    let callback = RcBlock::new(move |_| signal.store(true, Ordering::Release));
    // SAFETY: The copied block captures only a Send+Sync atomic flag. Tokens and center
    // remain on this monitor thread until the registrations are removed below.
    let observers = unsafe {
        [
            foreground.then_some(NSWorkspaceSessionDidResignActiveNotification),
            Some(NSWorkspaceWillPowerOffNotification),
        ]
        .into_iter()
        .flatten()
        .map(|name| {
            center.addObserverForName_object_queue_usingBlock(
                Some(name),
                Some(&workspace),
                None,
                &callback,
            )
        })
        .collect::<Vec<_>>()
    };
    let result = (|| {
        if (foreground && !graphics_active()?)
            || !same_session(session)
            || departed.load(Ordering::Acquire)
        {
            return Err(PermissionOutcome::AuthorizationUnavailable);
        }
        let run_loop = CFRunLoop::get_current();
        let source = keep_alive_source()?;
        let mode = unsafe { kCFRunLoopDefaultMode };
        run_loop.add_source(&source, mode);
        let listening = ready.send(Ok(())).is_ok();
        while listening && !stop.load(Ordering::Acquire) && !revocation.is_revoked() {
            // The real workspace notification latches even when switch-out and switch-back
            // happen between snapshots. Rechecking identity also catches SessionCreate changes.
            if departed.load(Ordering::Acquire)
                || !same_session(session)
                || (foreground && !graphics_active().unwrap_or(false))
            {
                revocation.invalidate();
                break;
            }
            CFRunLoop::run_in_mode(mode, Duration::from_millis(100), false);
        }
        run_loop.remove_source(&source, mode);
        Ok(())
    })();
    if let Err(error) = result {
        let _ = ready.send(Err(error));
    }
    for observer in observers {
        // SAFETY: This removes exactly the registrations created on the same retained center.
        unsafe {
            center.removeObserver((*observer).as_ref());
        }
    }
}

fn keep_alive_source() -> Result<CFRunLoopSource, PermissionOutcome> {
    extern "C" fn perform(_: *const std::ffi::c_void) {}
    let mut context = CFRunLoopSourceContext {
        version: 0,
        info: ptr::null_mut(),
        retain: None,
        release: None,
        copyDescription: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform,
    };
    // SAFETY: A version-zero source with no borrowed context keeps the monitor run loop alive.
    let raw = unsafe { CFRunLoopSourceCreate(ptr::null(), 0, &raw mut context) };
    if raw.is_null() {
        return Err(PermissionOutcome::AuthorizationUnavailable);
    }
    Ok(unsafe { CFRunLoopSource::wrap_under_create_rule(raw) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphics_session_requires_console_and_completed_login() {
        for (console, logged_in, active) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
            (false, false, false),
        ] {
            let dictionary = CFDictionary::from_CFType_pairs(&[
                (
                    CFString::new("kCGSSessionOnConsoleKey"),
                    CFBoolean::from(console),
                ),
                (
                    CFString::new("kCGSessionLoginDoneKey"),
                    CFBoolean::from(logged_in),
                ),
            ]);
            assert_eq!(
                graphics_session_active(&dictionary.into_untyped()),
                Ok(active)
            );
        }
    }

    #[test]
    fn graphics_session_rejects_missing_or_non_boolean_state() {
        let console = CFString::new("kCGSSessionOnConsoleKey");
        let login = CFString::new("kCGSessionLoginDoneKey");
        let enabled = CFBoolean::true_value().as_CFType();
        let invalid = CFString::new("true").as_CFType();
        for pairs in [
            vec![],
            vec![(console.clone(), enabled.clone())],
            vec![(login.clone(), enabled.clone())],
            vec![
                (console.clone(), invalid.clone()),
                (login.clone(), enabled.clone()),
            ],
            vec![(console, enabled), (login, invalid)],
        ] {
            let dictionary = CFDictionary::from_CFType_pairs(&pairs);
            assert_eq!(
                graphics_session_active(&dictionary.into_untyped()),
                Err(PermissionOutcome::AuthorizationUnavailable)
            );
        }
    }

    #[test]
    fn terminal_hangup_is_observed_without_consuming_input() {
        use std::{
            io::{Read, Write},
            os::fd::FromRawFd,
        };
        let mut descriptors = [0; 2];
        // A local pipe has the same POLLHUP readiness contract; no controlling terminal is touched.
        assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
        let mut reader = unsafe { File::from_raw_fd(descriptors[0]) };
        let mut writer = unsafe { File::from_raw_fd(descriptors[1]) };
        writer.write_all(b"input").unwrap();
        assert!(tty_alive(&reader, 100));
        let mut bytes = [0; 5];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"input");
        drop(writer);
        assert!(!tty_alive(&reader, 100));
    }
}
