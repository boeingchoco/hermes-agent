//! Pure rules of the event stream: order, repeats, gaps, and when to dial or ping again.

use crate::error::Error;
use serde_json::Value;
use std::time::Duration;
use tokio::time::Instant;

/// Position in the event log of one session. The server numbers events 1, 2, 3 … within an epoch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cursor {
    pub epoch: String,
    pub seq: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The next event, or one without a number.
    Deliver,
    Repeat,
    /// Events before this one are missing.
    Gap,
    /// The log started over: the position means nothing any more.
    NewEpoch,
}

impl Cursor {
    pub fn take(&mut self, event: &Value) -> Verdict {
        let Some(seq) = event["seq"].as_u64() else {
            return Verdict::Deliver;
        };
        if event["replay_epoch"].as_str().is_some_and(|epoch| epoch != self.epoch) {
            return Verdict::NewEpoch;
        }
        if seq <= self.seq {
            return Verdict::Repeat;
        }
        if seq > self.seq + 1 {
            return Verdict::Gap;
        }
        self.seq = seq;
        Verdict::Deliver
    }

    /// Takes everything the server still has after the cursor. `latest` ends the question: numbers
    /// that are missing from `log` do not exist.
    pub fn catch_up(&mut self, mut log: Vec<Value>, latest: u64) -> Vec<Value> {
        log.sort_by_key(|event| event["seq"].as_u64());
        log.retain(|event| match event["seq"].as_u64() {
            Some(seq) if seq > self.seq => {
                self.seq = seq;
                true
            }
            _ => false,
        });
        self.seq = self.seq.max(latest);
        log
    }
}

/// The part of a log that belongs to the running turn; the log may hold earlier turns. Events after
/// the snapshot are always kept, because nothing else tells about them.
pub(crate) fn running_turn(mut log: Vec<Value>, generation: Option<i64>, snapshot_seq: u64) -> Vec<Value> {
    let start = match generation {
        Some(generation) => log.iter().position(|event| event["execution_generation"] == generation),
        None => log.iter().rposition(|event| event["type"] == "message.start"),
    };
    let news = || log.iter().position(|event| event["seq"].as_u64() > Some(snapshot_seq));
    match start.or_else(news) {
        Some(start) => log.split_off(start),
        None => Vec::new(),
    }
}

/// The shortest and the longest wait before retry `attempt` (from 0). The real wait is random between
/// them, so that many clients do not come back at the same moment.
pub(crate) fn retry_wait(attempt: u32, error: &Error) -> (Duration, Duration) {
    // While no gateway answers, the web server starts one more process for every dial. After more than
    // 5 starts in 120 s each new one sleeps for minutes, so faster retries would keep it down.
    let shortest = match error {
        Error::Starting => Duration::from_secs(20),
        _ => Duration::ZERO,
    };
    let spread = Duration::from_millis((300 << attempt.min(10)).min(15_000));
    (shortest, shortest + spread)
}

/// A server that accepts and closes at once must not be dialled in a tight loop.
pub(crate) const STABLE: Duration = Duration::from_secs(5);

pub(crate) const PING_EVERY: Duration = Duration::from_secs(15);
const PROBE: Duration = Duration::from_secs(8);
/// What was sent last may still wait in the buffers of the system, and a question waits behind it.
const CALM: Duration = Duration::from_secs(30);

/// Notices a dead socket. Any inbound frame counts as life.
pub(crate) struct Heartbeat {
    /// Old gateways do not answer pings.
    enabled: bool,
    next: Instant,
    unanswered: u32,
    /// Set while somebody wants a quick answer: focus, wake, network change.
    probe: Option<Instant>,
    /// No quick questions before this.
    calm: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Beat {
    Wait,
    Ping,
    Dead,
}

impl Heartbeat {
    pub fn new(enabled: bool, now: Instant) -> Self {
        Heartbeat { enabled, next: now + PING_EVERY, unanswered: 0, probe: None, calm: None }
    }

    pub fn heard(&mut self, now: Instant) {
        self.next = now + PING_EVERY;
        self.unanswered = 0;
        self.probe = None;
    }

    /// A large message is going out. No answer can come before it is through.
    pub fn hold(&mut self, now: Instant) {
        self.heard(now);
        self.calm = Some(now + CALM);
    }

    /// Ask now and expect the answer within seconds.
    pub fn probe(&mut self, now: Instant) -> Beat {
        if !self.enabled || self.probe.is_some() || self.calm.is_some_and(|calm| now < calm) {
            return Beat::Wait;
        }
        self.probe = Some(now + PROBE);
        Beat::Ping
    }

    pub fn wake_at(&self) -> Option<Instant> {
        self.enabled.then(|| self.probe.map_or(self.next, |probe| probe.min(self.next)))
    }

    pub fn tick(&mut self, now: Instant) -> Beat {
        if self.probe.is_some_and(|until| now >= until) {
            return Beat::Dead;
        }
        if !self.enabled || now < self.next {
            return Beat::Wait;
        }
        // Far too late means the PC slept. The silence proves nothing then, so ask once more.
        let slept = now - self.next > PING_EVERY / 2;
        self.next = now + PING_EVERY;
        if slept {
            self.unanswered = 0;
            return self.probe(now);
        }
        if self.unanswered >= 2 {
            return Beat::Dead;
        }
        self.unanswered += 1;
        Beat::Ping
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(epoch: &str, seq: u64) -> Value {
        json!({"type":"message.delta","session_id":"s","replay_epoch":epoch,"seq":seq})
    }

    fn numbers(events: &[Value]) -> Vec<u64> {
        events.iter().filter_map(|event| event["seq"].as_u64()).collect()
    }

    #[test]
    fn events_are_delivered_once_and_in_order() {
        let mut cursor = Cursor { epoch: "a".into(), seq: 3 };
        assert_eq!(cursor.take(&event("a", 4)), Verdict::Deliver);
        assert_eq!(cursor.take(&event("a", 4)), Verdict::Repeat);
        assert_eq!(cursor.take(&event("a", 2)), Verdict::Repeat);
        assert_eq!(cursor.take(&event("a", 6)), Verdict::Gap);
        assert_eq!(cursor.seq, 4, "a gap does not move the cursor");
        assert_eq!(cursor.take(&event("a", 5)), Verdict::Deliver);
        assert_eq!(cursor.take(&event("b", 1)), Verdict::NewEpoch);
        assert_eq!(cursor.take(&json!({"type":"request.cancel","session_id":"s"})), Verdict::Deliver);
        assert_eq!(cursor, Cursor { epoch: "a".into(), seq: 5 });
    }

    #[test]
    fn a_log_fills_the_gap_without_repeats() {
        let mut cursor = Cursor { epoch: "a".into(), seq: 3 };
        let log = vec![event("a", 5), event("a", 2), event("a", 4), event("a", 5), event("a", 6)];
        assert_eq!(numbers(&cursor.catch_up(log, 6)), [4, 5, 6]);
        assert_eq!(cursor.take(&event("a", 6)), Verdict::Repeat);
        assert_eq!(cursor.take(&event("a", 7)), Verdict::Deliver);
        // The server knows of 9 but has nothing for 8 and 9: they are not waited for.
        assert!(cursor.catch_up(Vec::new(), 9).is_empty());
        assert_eq!(cursor.take(&event("a", 10)), Verdict::Deliver);
    }

    #[test]
    fn only_the_running_turn_is_replayed() {
        let turn = |kind: &str, seq: u64, generation: Option<i64>| {
            let mut event = json!({"type":kind,"seq":seq});
            if let Some(generation) = generation {
                event["execution_generation"] = generation.into();
            }
            event
        };
        let log = vec![
            turn("session.info", 1, None),
            turn("message.start", 2, Some(1)),
            turn("message.complete", 3, Some(1)),
            turn("session.info", 4, None),
            turn("message.start", 5, Some(2)),
            turn("session.updated", 6, None),
            turn("message.delta", 7, Some(2)),
        ];
        assert_eq!(numbers(&running_turn(log.clone(), Some(2), 7)), [5, 6, 7]);
        assert_eq!(numbers(&running_turn(log.clone(), None, 7)), [5, 6, 7]);
        assert!(running_turn(log.clone(), Some(3), 7).is_empty());
        assert_eq!(numbers(&running_turn(log, Some(3), 5)), [6, 7], "newer than the snapshot");
    }

    #[test]
    fn waits_grow_to_a_limit() {
        let waits: Vec<_> =
            [0, 1, 2, 5, 6, 40].iter().map(|n| retry_wait(*n, &Error::ConnectionLost).1.as_millis()).collect();
        assert_eq!(waits, [300, 600, 1200, 9600, 15_000, 15_000]);
        // The server itself holds such a dial for 10 s.
        let (shortest, _) = retry_wait(0, &Error::Starting);
        assert!(120 / (shortest.as_secs() + 10) < 5);
    }

    #[test]
    fn silence_ends_the_socket_after_three_intervals() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut beat = Heartbeat::new(true, start);
        assert_eq!(beat.tick(at(14)), Beat::Wait);
        assert_eq!(beat.tick(at(15)), Beat::Ping);
        assert_eq!(beat.tick(at(30)), Beat::Ping);
        assert_eq!(beat.tick(at(45)), Beat::Dead);

        let mut beat = Heartbeat::new(true, start);
        assert_eq!(beat.tick(at(15)), Beat::Ping);
        beat.heard(at(16));
        assert_eq!(beat.wake_at(), Some(at(31)));
        assert_eq!(beat.tick(at(31)), Beat::Ping);
        assert_eq!(beat.tick(at(46)), Beat::Ping);
    }

    #[test]
    fn after_sleep_one_quick_question_decides() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut beat = Heartbeat::new(true, start);
        assert_eq!(beat.tick(at(3600)), Beat::Ping);
        assert_eq!(beat.wake_at(), Some(at(3608)));
        assert_eq!(beat.tick(at(3608)), Beat::Dead);

        assert_eq!(beat.probe(at(3608)), Beat::Wait, "already asked");
        beat.heard(at(3601));
        assert_eq!(beat.tick(at(3608)), Beat::Wait);

        let mut busy = Heartbeat::new(true, start);
        assert_eq!(busy.probe(at(1)), Beat::Ping);
        busy.hold(at(2));
        assert_eq!((busy.tick(at(9)), busy.probe(at(9))), (Beat::Wait, Beat::Wait), "a file is going out");
        assert_eq!(busy.probe(at(32)), Beat::Ping);

        let mut old = Heartbeat::new(false, start);
        assert_eq!((old.probe(at(1)), old.wake_at(), old.tick(at(999))), (Beat::Wait, None, Beat::Wait));
    }
}
