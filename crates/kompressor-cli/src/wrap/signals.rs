//! Signals while an agent runs, and the exit code they become.

use crate::error::{CliError, CliResult};

/// The ways this process is asked to stop from outside: SIGTERM and SIGHUP on
/// Unix; the console window closing, or the user logging off, on Windows. A
/// restart or shutdown reaches an interactive process as a logoff: Windows
/// sends its shutdown event to services only.
///
/// Made before the session starts and kept until its cleanup is done. A console
/// tells its processes about a close one at a time, the agent first, so this
/// one may hear of it only once the agent has gone and the cleanup is under
/// way; a close that finds no listener then ends the process on the spot,
/// halfway through. While one listens, tokio holds the process for the few
/// seconds Windows allows instead.
pub(super) struct Termination {
    #[cfg(unix)]
    signals: Option<(tokio::signal::unix::Signal, tokio::signal::unix::Signal)>,
    #[cfg(windows)]
    signals: Option<(
        tokio::signal::windows::CtrlClose,
        tokio::signal::windows::CtrlLogoff,
    )>,
    /// Whether it has been heard.
    fired: bool,
}

impl Termination {
    pub(super) fn new() -> Termination {
        #[cfg(unix)]
        let signals = {
            use tokio::signal::unix::{SignalKind, signal};
            signal(SignalKind::terminate())
                .ok()
                .zip(signal(SignalKind::hangup()).ok())
        };
        #[cfg(windows)]
        let signals = {
            use tokio::signal::windows::{ctrl_close, ctrl_logoff};
            ctrl_close().ok().zip(ctrl_logoff().ok())
        };
        Termination {
            #[cfg(any(unix, windows))]
            signals,
            fired: false,
        }
    }

    /// Resolve when the process is asked to stop: never, where it cannot be.
    pub(super) async fn recv(&mut self) {
        #[cfg(any(unix, windows))]
        if let Some((first, second)) = &mut self.signals {
            tokio::select! {
                _ = first.recv() => {}
                _ = second.recv() => {}
            }
            self.fired = true;
            say!("\nkompressor: stopping, restoring what this session changed");
            return;
        }
        std::future::pending().await
    }

    /// Resolve once the process has been asked to stop, whether that was
    /// before this was called or is yet to come.
    pub(super) async fn hurried(&mut self) {
        if !self.fired {
            self.recv().await;
        }
    }
}

/// The keys that interrupt a session: Ctrl-C, and on Windows Ctrl-Break too.
///
/// Made once, before the session starts anything, and kept to its end: a key
/// pressed while nothing listens takes the default action, which ends this
/// process before it has put anything back.
pub(super) struct Interrupts {
    #[cfg(unix)]
    pub(super) keys: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    pub(super) keys: Option<(
        tokio::signal::windows::CtrlC,
        tokio::signal::windows::CtrlBreak,
    )>,
}

impl Interrupts {
    pub(super) fn new() -> Interrupts {
        Interrupts {
            #[cfg(unix)]
            keys: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok(),
            #[cfg(windows)]
            keys: tokio::signal::windows::ctrl_c()
                .ok()
                .zip(tokio::signal::windows::ctrl_break().ok()),
        }
    }

    pub(super) async fn recv(&mut self) {
        #[cfg(unix)]
        if let Some(c) = &mut self.keys {
            c.recv().await;
            return;
        }
        #[cfg(windows)]
        if let Some((c, brk)) = &mut self.keys {
            tokio::select! {
                _ = c.recv() => {}
                _ = brk.recv() => {}
            }
            return;
        }
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// What the agent's exit status makes ours.
///
/// The agent's exit code is the user's answer, not ours, so it is passed on
/// as it is: every non-zero status used to become 1, and an agent killed by a
/// signal — which has no code at all — was reported as success.
pub(super) fn exit_of(status: std::process::ExitStatus) -> CliResult {
    match status.code() {
        Some(0) => Ok(()),
        Some(code) => Err(CliError::AgentExit(code)),
        None => Err(CliError::AgentExit(signal_exit(status))),
    }
}

/// `128 + signal`, the shell's convention for a process a signal ended.
#[cfg(unix)]
fn signal_exit(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    128 + status.signal().unwrap_or(0)
}

#[cfg(not(unix))]
fn signal_exit(_status: std::process::ExitStatus) -> i32 {
    1
}
