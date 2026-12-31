use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Condvar, Mutex, PoisonError},
};

/// Output queued for a client past this is dropped, and the sessions it came
/// from sent anew once the client has caught up.
const MAX_QUEUED: usize = 4 << 20;

pub type Frame = Arc<Vec<u8>>;

/// What one client has yet to be sent.
#[derive(Default)]
pub struct Outbox {
    queue: Mutex<Queue>,
    changed: Condvar,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<(Option<u64>, Frame)>,
    /// Bytes of queued output; everything else is small and never dropped.
    output: usize,
    behind: BTreeSet<u64>,
    closed: bool,
}

pub enum Next {
    Send(Frame),
    /// Everything else is sent; these sessions need a new snapshot.
    Resync(BTreeSet<u64>),
    Closed,
}

impl Outbox {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn push(&self, frame: Frame) {
        self.lock().frames.push_back((None, frame));
        self.changed.notify_one();
    }

    pub fn push_output(&self, session: u64, frame: Frame) {
        let mut queue = self.lock();
        if queue.behind.contains(&session) {
            return;
        }
        if queue.output + frame.len() > MAX_QUEUED {
            queue.behind.insert(session);
            queue.drop_output(session);
        } else {
            queue.output += frame.len();
            queue.frames.push_back((Some(session), frame));
        }
        self.changed.notify_one();
    }

    pub fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_one();
    }

    /// Waits for something to do.
    pub fn next(&self) -> Next {
        let mut queue = self.lock();
        loop {
            if queue.closed {
                return Next::Closed;
            }
            if let Some((session, frame)) = queue.frames.pop_front() {
                if session.is_some() {
                    queue.output -= frame.len();
                }
                return Next::Send(frame);
            }
            if !queue.behind.is_empty() {
                return Next::Resync(queue.behind.clone());
            }
            queue = self
                .changed
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// `snapshot` holds everything `session` has printed so far; output
    /// pushed from now on follows it.
    pub fn resync(&self, session: u64, snapshot: Option<Frame>) {
        let mut queue = self.lock();
        queue.behind.remove(&session);
        if let Some(snapshot) = snapshot {
            queue.frames.push_back((None, snapshot));
        }
    }
}

impl Queue {
    fn drop_output(&mut self, session: u64) {
        let mut dropped = 0;
        self.frames.retain(|(from, frame)| {
            let keep = *from != Some(session);
            if !keep {
                dropped += frame.len();
            }
            keep
        });
        self.output -= dropped;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_that_falls_behind_is_sent_a_snapshot_instead() {
        let outbox = Outbox::default();
        let half = Arc::new(vec![0; MAX_QUEUED / 2]);
        outbox.push_output(1, half.clone());
        outbox.push(Arc::new(b"kept".to_vec()));
        outbox.push_output(1, half.clone());
        outbox.push_output(1, half.clone());
        outbox.push_output(1, half.clone());
        assert!(matches!(outbox.next(), Next::Send(frame) if *frame == b"kept"));
        let Next::Resync(behind) = outbox.next() else {
            panic!("expected a resync");
        };
        assert_eq!(behind, BTreeSet::from([1]));
        outbox.resync(1, Some(Arc::new(b"snapshot".to_vec())));
        outbox.push_output(1, Arc::new(b"later".to_vec()));
        assert!(matches!(outbox.next(), Next::Send(frame) if *frame == b"snapshot"));
        assert!(matches!(outbox.next(), Next::Send(frame) if *frame == b"later"));
        outbox.close();
        assert!(matches!(outbox.next(), Next::Closed));
    }
}
