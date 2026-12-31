use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::{
    sync::Notify,
    time::{Instant, timeout_at},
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
    changed: Notify,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Frame>,
    /// Sessions whose screens changed. How they look is only worked out
    /// once the client can be sent it, so nothing piles up.
    stale: BTreeSet<u64>,
    /// The sizes of the updates the client has yet to say it has drawn.
    unseen: VecDeque<usize>,
    /// When the next round of drawing may be.
    draw_at: Option<Instant>,
}

pub enum Next {
    Send(Frame),
    /// Everything else is sent; these sessions need drawing.
    Draw(BTreeSet<u64>),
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

    /// Waits for something to do. Only one may at a time.
    pub async fn next(&self) -> Next {
        loop {
            let draw_at = {
                let mut queue = self.lock();
                if let Some(frame) = queue.frames.pop_front() {
                    return Next::Send(frame);
                }
                let behind = queue.unseen.iter().sum::<usize>() >= MAX_UNSEEN;
                if queue.stale.is_empty() || behind {
                    None
                } else {
                    let now = Instant::now();
                    match queue.draw_at {
                        Some(at) if at > now => Some(at),
                        _ => {
                            queue.draw_at = Some(now + FRAME);
                            return Next::Draw(std::mem::take(&mut queue.stale));
                        }
                    }
                }
            };
            // Anything that changed since the lock was let go is remembered.
            let changed = self.changed.notified();
            match draw_at {
                Some(at) => _ = timeout_at(at, changed).await,
                None => changed.await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn changes_are_merged_and_wait_for_a_client_that_is_behind() {
        let outbox = Outbox::default();
        outbox.redraw(1);
        outbox.redraw(2);
        outbox.redraw(1);
        outbox.push(Arc::new(b"first".to_vec()));
        assert!(matches!(outbox.next().await, Next::Send(frame) if *frame == b"first"));
        let next = outbox.next().await;
        assert!(matches!(next, Next::Draw(stale) if stale == BTreeSet::from([1, 2])));

        outbox.sent_drawing(MAX_UNSEEN);
        outbox.redraw(1);
        let early = tokio::time::timeout(FRAME * 5, outbox.next()).await;
        assert!(early.is_err(), "drew for a client that is behind");
        outbox.drawn();
        let next = outbox.next().await;
        assert!(matches!(next, Next::Draw(stale) if stale == BTreeSet::from([1])));
    }
}
