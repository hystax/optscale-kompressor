//! Raising this process's open-file limit.
//!
//! A proxied connection takes two descriptors, and the soft limit a service
//! starts with was chosen for programs that use `select`: 1024 under systemd,
//! 256 under launchd. The hard limit beside it is usually far higher, and
//! raising the one to the other needs no privilege.

/// Enough for tens of thousands of connections, and low enough that a leak
/// still ends in an error rather than in the kernel's memory.
#[cfg(unix)]
const WANTED: u64 = 65_536;

/// What macOS accepts where `kern.maxfilesperproc` is below [`WANTED`]: its
/// `OPEN_MAX`.
#[cfg(unix)]
const FALLBACK: u64 = 10_240;

/// Raise the soft limit towards the hard one. Never lowers it, and a refusal
/// is logged rather than fatal: the proxy works under the old limit, for fewer
/// connections.
#[cfg(unix)]
pub(crate) fn raise() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let limit = getrlimit(Resource::Nofile);
    let mut refused = None;
    for wanted in [WANTED, FALLBACK] {
        let Some(target) = target(limit.current, limit.maximum, wanted) else {
            break;
        };
        let raised = Rlimit {
            current: Some(target),
            maximum: limit.maximum,
        };
        match setrlimit(Resource::Nofile, raised) {
            Ok(()) => {
                tracing::info!(
                    from = limit.current,
                    to = target,
                    "raised the open-file limit"
                );
                return;
            }
            Err(error) => refused = Some(error),
        }
    }
    if let Some(error) = refused {
        tracing::warn!(limit = limit.current, %error, "could not raise the open-file limit");
    } else if limit.current.is_some_and(|current| current < FALLBACK) {
        tracing::warn!(
            limit = limit.current,
            "the open-file limit is low and its hard limit does not allow more"
        );
    }
}

/// Windows has no such limit on sockets.
#[cfg(not(unix))]
pub fn raise() {}

/// The soft limit to ask for, or `None` when the current one is already as
/// good. `None` as a limit means unlimited.
#[cfg(unix)]
fn target(current: Option<u64>, maximum: Option<u64>, wanted: u64) -> Option<u64> {
    let target = maximum.map_or(wanted, |maximum| maximum.min(wanted));
    current
        .is_some_and(|current| current < target)
        .then_some(target)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_limit_goes_up_to_what_is_allowed_and_never_down() {
        assert_eq!(target(Some(1_024), Some(524_288), WANTED), Some(WANTED));
        assert_eq!(target(Some(256), None, WANTED), Some(WANTED));
        assert_eq!(target(Some(1_024), Some(4_096), WANTED), Some(4_096));
        assert_eq!(target(Some(4_096), Some(4_096), WANTED), None);
        assert_eq!(target(Some(100_000), Some(524_288), WANTED), None);
        assert_eq!(target(None, None, WANTED), None);
    }
}
