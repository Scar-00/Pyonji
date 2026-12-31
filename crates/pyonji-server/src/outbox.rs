use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// The time between two rounds of drawing. A change after a quiet moment is
/// sent at once; only what follows sooner than this waits.
const FRAME: Duration = Duration::from_millis(8);
/// Bytes of drawing a client may have yet to deal with before it is sent no
/// more. Enough to fill a slow link, too little to lag far behind on it.
const MAX_UNSEEN: usize = 128 << 10;

pub type Frame = Arc<Vec<u8>>;

/// What one client has yet to be sent.
#[derive(Default)]
pub struct Outbox {
    queue: Mutex<Queue>,
    changed: Condvar,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Frame>,
    /// Sessions whose screens changed. How they look is only worked out
    /// once the client can be sent it, so nothing piles up.
    stale: BTreeSet<u64>,
    /// The sizes of the updates the client has yet to say it has drawn.
    unseen: VecDeque<usize>,
    drawn_at: Option<Instant>,
    closed: bool,
}

pub enum Next {
    Send(Frame),
    /// Everything else is sent; these sessions need drawing.
    Draw(BTreeSet<u64>),
    Closed,
}

impl Outbox {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn push(&self, frame: Frame) {
        self.lock().frames.push_back(frame);
        self.changed.notify_one();
    }

    /// `session` no longer looks as it was last drawn.
    pub fn redraw(&self, session: u64) {
        if self.lock().stale.insert(session) {
            self.changed.notify_one();
        }
    }

    pub fn sent_drawing(&self, bytes: usize) {
        self.lock().unseen.push_back(bytes);
    }

    pub fn drawn(&self) {
        self.lock().unseen.pop_front();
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
            if let Some(frame) = queue.frames.pop_front() {
                return Next::Send(frame);
            }
            let ready = !queue.stale.is_empty() && queue.unseen.iter().sum::<usize>() < MAX_UNSEEN;
            let wait = queue
                .drawn_at
                .map_or(Duration::ZERO, |at| FRAME.saturating_sub(at.elapsed()));
            if ready && wait.is_zero() {
                queue.drawn_at = Some(Instant::now());
                return Next::Draw(std::mem::take(&mut queue.stale));
            }
            queue = if ready {
                self.changed
                    .wait_timeout(queue, wait)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            } else {
                self.changed
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner)
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_merged_and_wait_for_a_client_that_is_behind() {
        let outbox = Outbox::default();
        outbox.redraw(1);
        outbox.redraw(2);
        outbox.redraw(1);
        outbox.push(Arc::new(b"first".to_vec()));
        assert!(matches!(outbox.next(), Next::Send(frame) if *frame == b"first"));
        assert!(matches!(outbox.next(), Next::Draw(stale) if stale == BTreeSet::from([1, 2])));

        outbox.sent_drawing(MAX_UNSEEN);
        outbox.redraw(1);
        std::thread::scope(|scope| {
            let next = scope.spawn(|| outbox.next());
            std::thread::sleep(FRAME * 5);
            assert!(!next.is_finished(), "drew for a client that is behind");
            outbox.drawn();
            assert!(matches!(next.join().unwrap(), Next::Draw(stale) if stale == BTreeSet::from([1])));
        });
        outbox.close();
        assert!(matches!(outbox.next(), Next::Closed));
    }
}
