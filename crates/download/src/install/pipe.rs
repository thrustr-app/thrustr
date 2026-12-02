use super::{lock, stopped};
use std::{
    collections::VecDeque,
    io::{self, Read},
    mem,
    sync::{Arc, Condvar, Mutex, PoisonError},
    task::{Context, Poll, Waker},
};

const MAX_QUEUED: usize = 8 * 1024 * 1024;
/// If the wanted byte is within this distance ahead of the download, skip to
/// it rather than starting a new request.
const MAX_SKIP: u64 = 1024 * 1024;

/// Hands bytes from async feeds to the blocking decode thread.
#[derive(Default)]
pub struct Pipe {
    state: Mutex<State>,
    reader: Condvar,
}

impl Pipe {
    pub fn poll_next(&self, cx: &mut Context<'_>) -> Poll<io::Result<Option<(u64, u64)>>> {
        let mut state = lock(&self.state);
        if let Some(result) = &state.finished {
            return Poll::Ready(match result {
                Ok(()) => Ok(None),
                Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
            });
        }
        match state.want {
            Some(want) => Poll::Ready(Ok(Some(want))),
            None => {
                state.next_wakers.register(cx.waker());
                Poll::Pending
            }
        }
    }

    pub fn start_feed(self: &Arc<Self>) -> Option<Feeder> {
        let mut state = lock(&self.state);
        let (at, end) = state.want.take()?;
        let id = state.next_feed_id;
        state.next_feed_id += 1;
        state.feed = Some(Feed { id, at, end });
        state.queue.clear();
        state.queued_at = at;
        Some(Feeder {
            pipe: self.clone(),
            id,
        })
    }

    /// Blocks until the bytes at `at` arrive and copies what fits into `buf`.
    /// `end` is where the reader expects to stop.
    pub fn read(&self, at: u64, end: u64, buf: &mut [u8]) -> io::Result<usize> {
        // The range can't be empty as its feed would stop right away.
        let want = (at, end.max(at + 1));
        let mut state = lock(&self.state);
        loop {
            if state.closed {
                return Err(stopped());
            }

            let queue_end = state.queued_at + state.queue.len() as u64;
            if (state.queued_at..queue_end).contains(&at) {
                let skipped = (at - state.queued_at) as usize;
                state.queue.drain(..skipped);
                let len = state.queue.read(buf).expect("reading memory doesn't fail");
                state.queued_at = at + len as u64;
                wake(&mut state.feed_waker);
                return Ok(len);
            }

            // The feed always picks up where the queue ends.
            let arriving = state
                .feed
                .as_ref()
                .is_some_and(|feed| (feed.at..feed.end).contains(&at) && at - feed.at <= MAX_SKIP);
            if arriving {
                state.queued_at = queue_end;
                state.queue.clear();
                wake(&mut state.feed_waker);
            } else if state.want != Some(want) {
                state.want = Some(want);
                state.feed = None;
                state.next_wakers.wake();
                wake(&mut state.feed_waker);
            }
            state = self
                .reader
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub fn finish(&self, result: io::Result<()>) {
        let mut state = lock(&self.state);
        state.finished = Some(result);
        state.finish_wakers.wake();
        state.next_wakers.wake();
        wake(&mut state.feed_waker);
    }

    pub fn poll_finished(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = lock(&self.state);
        if state.finished.is_some() {
            return Poll::Ready(());
        }
        state.finish_wakers.register(cx.waker());
        Poll::Pending
    }

    pub fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.want = None;
        // Stoppers hold the pipe until the call ends, so free the queue now.
        state.queue = VecDeque::new();
        state.next_wakers.wake();
        wake(&mut state.feed_waker);
        self.reader.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }
}

/// Feeds the bytes of one range. Ends its feed when dropped.
pub struct Feeder {
    pipe: Arc<Pipe>,
    id: u64,
}

impl Feeder {
    pub fn poll_push(&self, cx: &mut Context<'_>, data: &[u8]) -> Poll<Pushed> {
        let mut guard = lock(&self.pipe.state);
        let state = &mut *guard;
        let feed = match &mut state.feed {
            Some(feed)
                if feed.id == self.id
                    && feed.at < feed.end
                    && state.finished.is_none()
                    && !state.closed =>
            {
                feed
            }
            _ => return Poll::Ready(Pushed::Stop),
        };

        let room = MAX_QUEUED.saturating_sub(state.queue.len());
        if room == 0 {
            state.feed_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }

        let len = (data.len().min(room) as u64).min(feed.end - feed.at);
        feed.at += len;
        state.queue.extend(&data[..len as usize]);
        drop(guard);
        self.pipe.reader.notify_all();
        Poll::Ready(Pushed::Taken(len as usize))
    }
}

impl Drop for Feeder {
    fn drop(&mut self) {
        let mut state = lock(&self.pipe.state);
        if state.feed.as_ref().is_some_and(|feed| feed.id == self.id) {
            state.feed = None;
            self.pipe.reader.notify_all();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Pushed {
    Taken(usize),
    /// The feed isn't wanted anymore.
    Stop,
}

#[derive(Default)]
struct State {
    /// The range the decode thread is waiting for that no feed has taken yet.
    want: Option<(u64, u64)>,
    feed: Option<Feed>,
    next_feed_id: u64,
    queue: VecDeque<u8>,
    /// Position of the queue's first byte.
    queued_at: u64,
    finished: Option<io::Result<()>>,
    closed: bool,
    next_wakers: Wakers,
    feed_waker: Option<Waker>,
    finish_wakers: Wakers,
}

#[derive(Default)]
struct Wakers(Vec<Waker>);

impl Wakers {
    fn register(&mut self, waker: &Waker) {
        if !self.0.iter().any(|w| w.will_wake(waker)) {
            self.0.push(waker.clone());
        }
    }

    fn wake(&mut self) {
        mem::take(&mut self.0).into_iter().for_each(Waker::wake);
    }
}

struct Feed {
    id: u64,
    /// Position of the next byte it delivers.
    at: u64,
    end: u64,
}

fn wake(waker: &mut Option<Waker>) {
    if let Some(waker) = waker.take() {
        waker.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::{Feeder, MAX_QUEUED, Pipe, Pushed, lock};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll, Wake, Waker},
    };

    fn push(feeder: &Feeder, data: &[u8]) -> Poll<Pushed> {
        feeder.poll_push(&mut Context::from_waker(Waker::noop()), data)
    }

    fn feeding(end: u64) -> Feeder {
        let pipe = Arc::new(Pipe::default());
        lock(&pipe.state).want = Some((0, end));
        pipe.start_feed().unwrap()
    }

    #[test]
    fn the_queue_never_exceeds_its_max() {
        let feeder = feeding(u64::MAX);

        let almost = MAX_QUEUED - 1;
        assert_eq!(
            push(&feeder, &vec![0; almost]),
            Poll::Ready(Pushed::Taken(almost))
        );
        assert_eq!(push(&feeder, &[0; 2]), Poll::Ready(Pushed::Taken(1)));
        assert_eq!(push(&feeder, &[0]), Poll::Pending);
    }

    #[test]
    fn a_complete_feed_stops_even_while_the_queue_is_full() {
        let feeder = feeding(MAX_QUEUED as u64);

        let full = push(&feeder, &vec![0; MAX_QUEUED]);

        assert_eq!(full, Poll::Ready(Pushed::Taken(MAX_QUEUED)));
        assert_eq!(push(&feeder, &[0]), Poll::Ready(Pushed::Stop));
    }

    #[test]
    fn pushing_nothing_keeps_the_feed_open() {
        let feeder = feeding(1000);

        assert_eq!(push(&feeder, &[]), Poll::Ready(Pushed::Taken(0)));
        assert_eq!(push(&feeder, &[0; 1000]), Poll::Ready(Pushed::Taken(1000)));
        assert_eq!(push(&feeder, &[0]), Poll::Ready(Pushed::Stop));
    }

    #[test]
    fn closing_frees_the_queue() {
        let feeder = feeding(u64::MAX);
        let _ = push(&feeder, &vec![0; MAX_QUEUED]);

        feeder.pipe.close();

        assert_eq!(lock(&feeder.pipe.state).queue.capacity(), 0);
        assert_eq!(push(&feeder, &[0]), Poll::Ready(Pushed::Stop));
    }

    #[test]
    fn a_waiter_that_polls_repeatedly_is_woken_once() {
        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        let pipe = Pipe::default();
        for _ in 0..1000 {
            assert!(pipe.poll_finished(&mut cx).is_pending());
        }

        pipe.finish(Ok(()));

        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        assert!(pipe.poll_finished(&mut cx).is_ready());
    }

    #[test]
    fn wakes_every_task_waiting_for_a_range() {
        let pipe = Pipe::default();
        let wakes: [Arc<Wakes>; 2] = Default::default();
        for wakes in &wakes {
            let waker = Waker::from(wakes.clone());
            let mut cx = Context::from_waker(&waker);
            assert!(pipe.poll_next(&mut cx).is_pending());
        }

        pipe.finish(Ok(()));

        for wakes in &wakes {
            assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        }
    }

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}
