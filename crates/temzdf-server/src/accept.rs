//! Accepting connections on a listening socket: the session's
//! (`daemon.rs`) and the forward-search requests' (`forward.rs`).

use std::io;
use std::time::Duration;

/// The wait after the first of failed accepts in a row; it doubles with
/// each further one up to [`MAX_WAIT`] (as Go's net/http server waits).
const FIRST_WAIT: Duration = Duration::from_millis(5);
const MAX_WAIT: Duration = Duration::from_secs(1);

/// Hand each connection `incoming` yields to `accepted` until it returns
/// false or `incoming` ends. A failed accept (out of descriptors: the
/// connection stays queued, and accepting again fails at once) waits
/// before the next one, `wait` taking the time, longer while they keep
/// failing, so the thread does not spin; only the first failure of a run
/// goes to `log`.
pub(crate) fn accept_loop<S>(
    incoming: impl IntoIterator<Item = io::Result<S>>,
    mut accepted: impl FnMut(S) -> bool,
    mut wait: impl FnMut(Duration),
    mut log: impl FnMut(&io::Error),
) {
    // The wait after the next failure; none: the last accept worked.
    let mut next: Option<Duration> = None;
    for result in incoming {
        match result {
            Ok(stream) => {
                next = None;
                if !accepted(stream) {
                    return;
                }
            }
            Err(e) => {
                let delay = match next {
                    None => {
                        log(&e);
                        FIRST_WAIT
                    }
                    Some(d) => d,
                };
                next = Some((delay * 2).min(MAX_WAIT));
                wait(delay);
            }
        }
    }
}

/// [`accept_loop`]'s log for the session server.
pub(crate) fn log_accept_error(what: &str) -> impl FnMut(&io::Error) {
    move |e| eprintln!("temzdf server: cannot accept a connection on {what}: {e} (trying again)")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// What `accept_loop` waited and logged for `results` (true: a
    /// connection), handling `stop_after` connections at most.
    fn run(results: &[bool], stop_after: usize) -> (Vec<Duration>, usize, usize) {
        let (mut waits, mut logged, mut handled) = (Vec::new(), 0, 0);
        let incoming = results.iter().map(|&ok| if ok { Ok(()) } else { Err(io::Error::other("too many open files")) });
        accept_loop(
            incoming,
            |()| {
                handled += 1;
                handled < stop_after
            },
            |d| waits.push(d),
            |_| logged += 1,
        );
        (waits, logged, handled)
    }

    #[test]
    fn failing_accepts_wait_longer_and_longer_up_to_a_second() {
        let (waits, logged, _) = run(&[false; 11], usize::MAX);
        let expected: Vec<Duration> = [5, 10, 20, 40, 80, 160, 320, 640, 1000, 1000, 1000].map(ms).to_vec();
        assert_eq!(waits, expected);
        assert_eq!(logged, 1, "only the first of a run is logged");
    }

    #[test]
    fn a_connection_resets_the_wait() {
        let (waits, logged, handled) = run(&[false, false, false, true, false, false, true], usize::MAX);
        assert_eq!(waits, [5, 10, 20, 5, 10].map(ms));
        assert_eq!((logged, handled), (2, 2));
    }

    #[test]
    fn the_handler_ends_the_loop() {
        let (waits, _, handled) = run(&[true, true, false, true], 2);
        assert_eq!((waits.len(), handled), (0, 2));
    }
}
