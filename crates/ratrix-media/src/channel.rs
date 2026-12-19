#![forbid(unsafe_code)]

//! Bounded, non-blocking drop-oldest media frame channels.
//!
//! Real-time PipeWire / WGC / WASAPI capture callbacks must never block or build unbounded latency
//! queues. [`FrameSender::send_drop_oldest`] performs an O(1) locked ring push, evicting the oldest
//! unread frame when full and notifying async consumers via `tokio::sync::Notify`.

use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use tokio::sync::Notify;

use crate::error::MediaValidationError;

/// Default bounded queue depth for captured video frames (~33 ms at 60 FPS).
pub const DEFAULT_VIDEO_QUEUE_CAPACITY: usize = 2;

/// Default bounded queue depth for captured 48 kHz audio packets.
pub const DEFAULT_AUDIO_QUEUE_CAPACITY: usize = 16;

/// Outcome of a non-blocking [`FrameSender::send_drop_oldest`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    Enqueued,
    ReplacedOldest,
}

/// Error returned when all [`FrameReceiver`] handles have been dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelClosed<T>(pub T);

/// Error returned by [`FrameReceiver::try_recv`] or [`FrameReceiver::recv_latest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryRecvError {
    Empty,
    Disconnected,
}

/// Error returned by [`FrameReceiver::recv_timeout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecvTimeoutError {
    Timeout,
    Disconnected,
}

/// Snapshot of queue capacity and drop-oldest counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameChannelMetrics {
    pub capacity: usize,
    pub queued: usize,
    pub enqueued_total: u64,
    pub dropped_oldest_total: u64,
}

struct QueueState<T> {
    buf: VecDeque<T>,
    capacity: usize,
    sender_count: usize,
    receiver_closed: bool,
    enqueued_total: u64,
    dropped_oldest_total: u64,
}

struct FrameQueueInner<T> {
    state: Mutex<QueueState<T>>,
    ready: Condvar,
    notify_rx: Notify,
}

/// Producer half of a bounded drop-oldest frame channel.
pub struct FrameSender<T> {
    inner: Arc<FrameQueueInner<T>>,
}

/// Consumer half of a bounded drop-oldest frame channel.
pub struct FrameReceiver<T> {
    inner: Arc<FrameQueueInner<T>>,
}

/// Creates a bounded drop-oldest frame channel, returning an error if `capacity == 0`.
pub fn try_frame_channel<T>(
    capacity: usize,
) -> Result<(FrameSender<T>, FrameReceiver<T>), MediaValidationError> {
    if capacity == 0 {
        return Err(MediaValidationError::InvalidQueueCapacity);
    }
    Ok(build_channel(capacity))
}

/// Creates a bounded drop-oldest frame channel (clamping `capacity` to at least `1`).
pub fn frame_channel<T>(capacity: usize) -> (FrameSender<T>, FrameReceiver<T>) {
    build_channel(capacity.max(1))
}

fn build_channel<T>(capacity: usize) -> (FrameSender<T>, FrameReceiver<T>) {
    let inner = Arc::new(FrameQueueInner {
        state: Mutex::new(QueueState {
            buf: VecDeque::with_capacity(capacity),
            capacity,
            sender_count: 1,
            receiver_closed: false,
            enqueued_total: 0,
            dropped_oldest_total: 0,
        }),
        ready: Condvar::new(),
        notify_rx: Notify::new(),
    });

    (
        FrameSender {
            inner: Arc::clone(&inner),
        },
        FrameReceiver { inner },
    )
}

impl<T> Clone for FrameSender<T> {
    fn clone(&self) -> Self {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.sender_count += 1;
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> Drop for FrameSender<T> {
    fn drop(&mut self) {
        let last_sender = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.sender_count = guard.sender_count.saturating_sub(1);
            guard.sender_count == 0
        };
        if last_sender {
            self.inner.ready.notify_all();
            self.inner.notify_rx.notify_waiters();
        }
    }
}

impl<T> Drop for FrameReceiver<T> {
    fn drop(&mut self) {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.receiver_closed = true;
        guard.buf.clear();
    }
}

impl<T> FrameSender<T> {
    /// Non-blocking O(1) push; evicts the oldest queued item if the ring buffer is full.
    pub fn send_drop_oldest(&self, item: T) -> Result<SendOutcome, ChannelClosed<T>> {
        let outcome = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.receiver_closed {
                return Err(ChannelClosed(item));
            }
            let outcome = if guard.buf.len() >= guard.capacity {
                guard.buf.pop_front();
                guard.dropped_oldest_total += 1;
                SendOutcome::ReplacedOldest
            } else {
                SendOutcome::Enqueued
            };
            guard.buf.push_back(item);
            guard.enqueued_total += 1;
            outcome
        };

        self.inner.ready.notify_one();
        self.inner.notify_rx.notify_one();
        Ok(outcome)
    }

    pub fn is_closed(&self) -> bool {
        let guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.receiver_closed
    }

    pub fn metrics(&self) -> FrameChannelMetrics {
        snapshot_metrics(&self.inner)
    }
}

impl<T> FrameReceiver<T> {
    /// Non-blocking pop of the oldest queued frame.
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(item) = guard.buf.pop_front() {
            Ok(item)
        } else if guard.sender_count == 0 {
            Err(TryRecvError::Disconnected)
        } else {
            Err(TryRecvError::Empty)
        }
    }

    /// Blocking pop of the oldest queued frame, waiting up to `timeout` on a condition variable.
    ///
    /// Wakes immediately when a producer enqueues a frame or closes the channel; on timeout
    /// returns [`RecvTimeoutError::Timeout`].
    pub fn recv_timeout(&self, timeout: Duration) -> Result<T, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(item) = guard.buf.pop_front() {
                return Ok(item);
            }
            if guard.sender_count == 0 {
                return Err(RecvTimeoutError::Disconnected);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RecvTimeoutError::Timeout);
            }
            let (next_guard, _) = self
                .inner
                .ready
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next_guard;
        }
    }

    /// Drains any stale queued frames and returns only the newest available frame.
    pub fn recv_latest(&self) -> Result<T, TryRecvError> {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(latest) = guard.buf.pop_back() {
            guard.buf.clear();
            Ok(latest)
        } else if guard.sender_count == 0 {
            Err(TryRecvError::Disconnected)
        } else {
            Err(TryRecvError::Empty)
        }
    }

    /// Asynchronously awaits the next frame (or returns `None` once all senders drop and queue drains).
    pub async fn recv(&self) -> Option<T> {
        loop {
            // Register notification BEFORE checking queue so no producer wakeup can be missed.
            let notified = self.inner.notify_rx.notified();
            match self.try_recv() {
                Ok(item) => return Some(item),
                Err(TryRecvError::Disconnected) => return None,
                Err(TryRecvError::Empty) => {}
            }
            notified.await;
        }
    }

    pub fn metrics(&self) -> FrameChannelMetrics {
        snapshot_metrics(&self.inner)
    }
}

fn snapshot_metrics<T>(inner: &FrameQueueInner<T>) -> FrameChannelMetrics {
    let guard = inner
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    FrameChannelMetrics {
        capacity: guard.capacity,
        queued: guard.buf.len(),
        enqueued_total: guard.enqueued_total,
        dropped_oldest_total: guard.dropped_oldest_total,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_capacity_is_rejected() {
        assert_eq!(
            try_frame_channel::<u32>(0).err(),
            Some(MediaValidationError::InvalidQueueCapacity)
        );
    }

    #[test]
    fn drop_oldest_evicts_stale_frames_and_tracks_metrics() {
        let (tx, rx) = frame_channel::<u32>(3);

        assert_eq!(tx.send_drop_oldest(1), Ok(SendOutcome::Enqueued));
        assert_eq!(tx.send_drop_oldest(2), Ok(SendOutcome::Enqueued));
        assert_eq!(tx.send_drop_oldest(3), Ok(SendOutcome::Enqueued));
        assert_eq!(tx.send_drop_oldest(4), Ok(SendOutcome::ReplacedOldest));
        assert_eq!(tx.send_drop_oldest(5), Ok(SendOutcome::ReplacedOldest));

        let m = tx.metrics();
        assert_eq!(m.capacity, 3);
        assert_eq!(m.queued, 3);
        assert_eq!(m.enqueued_total, 5);
        assert_eq!(m.dropped_oldest_total, 2);

        assert_eq!(rx.try_recv(), Ok(3));
        assert_eq!(rx.try_recv(), Ok(4));
        assert_eq!(rx.try_recv(), Ok(5));
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn recv_latest_discards_backlog() {
        let (tx, rx) = frame_channel::<u32>(4);
        let _ = tx.send_drop_oldest(10);
        let _ = tx.send_drop_oldest(20);
        let _ = tx.send_drop_oldest(30);
        assert_eq!(rx.recv_latest(), Ok(30));
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn recv_timeout_wakes_on_send_and_times_out_when_idle() {
        let (tx, rx) = frame_channel::<u32>(2);
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(5)),
            Err(RecvTimeoutError::Timeout)
        );
        let producer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            let _ = tx.send_drop_oldest(42);
            std::thread::sleep(Duration::from_millis(50));
        });
        let start = Instant::now();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(42));
        assert!(start.elapsed() < Duration::from_secs(1));
        producer.join().unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(5)),
            Err(RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn receiver_drop_closes_sender() {
        let (tx, rx) = frame_channel::<u32>(2);
        assert!(!tx.is_closed());
        drop(rx);
        assert!(tx.is_closed());
        assert_eq!(tx.send_drop_oldest(99), Err(ChannelClosed(99)));
    }

    #[tokio::test]
    async fn async_recv_wakes_and_drains_on_sender_drop() {
        let (tx, rx) = frame_channel::<u32>(2);
        let producer = std::thread::spawn(move || {
            for i in 1..=5 {
                let _ = tx.send_drop_oldest(i);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        });

        let mut received = Vec::new();
        while let Some(v) = rx.recv().await {
            received.push(v);
        }
        producer.join().unwrap();

        assert!(!received.is_empty());
        assert_eq!(*received.last().unwrap(), 5);
    }

    #[tokio::test]
    async fn stress_bounded_memory_under_fast_producer() {
        let (tx, rx) = frame_channel::<Vec<u8>>(DEFAULT_VIDEO_QUEUE_CAPACITY);
        let producer = std::thread::spawn(move || {
            for i in 0..500u16 {
                let _ = tx.send_drop_oldest(vec![i as u8; 1024]);
            }
        });

        producer.join().unwrap();
        let metrics = rx.metrics();
        assert!(metrics.queued <= DEFAULT_VIDEO_QUEUE_CAPACITY);
        assert_eq!(metrics.enqueued_total, 500);
        assert!(metrics.dropped_oldest_total >= 500 - DEFAULT_VIDEO_QUEUE_CAPACITY as u64);

        let mut drained = 0usize;
        while rx.recv().await.is_some() {
            drained += 1;
        }
        assert_eq!(drained, metrics.queued);
    }

    #[test]
    fn default_video_queue_capacity_is_bounded_drop_oldest() {
        assert_eq!(DEFAULT_VIDEO_QUEUE_CAPACITY, 2);
        let (tx, rx) = frame_channel::<u32>(DEFAULT_VIDEO_QUEUE_CAPACITY);
        assert!(!tx.is_closed());

        for i in 1..=100u32 {
            let _ = tx.send_drop_oldest(i);
        }
        let metrics = rx.metrics();
        assert_eq!(metrics.capacity, 2);
        assert_eq!(metrics.queued, 2);
        assert_eq!(metrics.dropped_oldest_total, 98);
        assert_eq!(rx.try_recv(), Ok(99));
        assert_eq!(rx.try_recv(), Ok(100));
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));

        drop(rx);
        assert!(tx.is_closed());
    }
}
