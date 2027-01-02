use async_trait::async_trait;
use core::task::{Context, Poll};
use event_thread::EventThread;
use futures::Stream;
use std::pin::Pin;

use std::task::ready;
use tokio::sync::mpsc::{Receiver, channel};

use super::{Capture, CaptureError, CaptureEvent, ScreenEdge};

mod edge_light;
mod event_thread;

pub(crate) use event_thread::monitors;

pub struct WindowsInputCapture {
    event_rx: Receiver<(ScreenEdge, CaptureEvent)>,
    event_thread: EventThread,
}

#[async_trait]
impl Capture for WindowsInputCapture {
    fn supports_monitors(&self) -> bool {
        true
    }

    fn set_edge_resistance(&mut self, distance: f64) {
        self.event_thread.set_edge_resistance(distance);
    }

    fn confirm_crossing(&mut self) {
        self.event_thread.confirm_crossing();
    }

    async fn create(&mut self, edge: ScreenEdge) -> Result<(), CaptureError> {
        self.event_thread.create(edge);
        Ok(())
    }

    async fn destroy(&mut self, edge: ScreenEdge) -> Result<(), CaptureError> {
        self.event_thread.destroy(edge);
        Ok(())
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        self.event_thread.release_capture();
        Ok(())
    }

    async fn release_at(&mut self, edge: ScreenEdge, fraction: u16) -> Result<(), CaptureError> {
        self.event_thread
            .release_at(edge, fraction)
            .await
            .map_err(|_| CaptureError::ActivationClosed)?
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }
}

impl WindowsInputCapture {
    pub(crate) fn new() -> Self {
        let (event_tx, event_rx) = channel(10);
        let event_thread = EventThread::new(event_tx);
        Self {
            event_thread,
            event_rx,
        }
    }
}

impl Stream for WindowsInputCapture {
    type Item = Result<(ScreenEdge, CaptureEvent), CaptureError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match ready!(self.event_rx.poll_recv(cx)) {
            None => Poll::Ready(None),
            Some(e) => Poll::Ready(Some(Ok(e))),
        }
    }
}
