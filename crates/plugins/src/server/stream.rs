//! The other way between a page and the script: what comes down is one answer
//! that doesn't end, what goes up are requests of their own. For browsers that
//! open no secure socket where the person went past the certificate's warning, as
//! Safari was known for (https://bugs.webkit.org/show_bug.cgi?id=145819). The
//! page tries the socket first. To the script, and for all limits, it is the same.

use super::socket::{Client, GONE, MOST_IN, SILENT, TOO_MUCH};
use super::{Hub, Permit, lock, plain};
use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use hyper::body::Frame;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc::{Receiver, Sender, channel};

/// Where a page says something; its number comes after this.
pub(super) const SAY: &str = "/~/say/";
/// In one request, each on a line of its own.
const MESSAGES: usize = 4;

/// One event at a time: what waits, waits where it is counted.
struct Feed(Receiver<Bytes>);

impl hyper::body::Body for Feed {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0.poll_recv(context).map(|event| event.map(|event| Ok(Frame::data(event))))
    }
}

/// As [`super::socket`]'s: whether it got as far as the system's own queue.
async fn push(feed: &Sender<Bytes>, event: String, most: Duration) -> bool {
    matches!(tokio::time::timeout(most, feed.send(event.into())).await, Ok(Ok(())))
}

impl Hub {
    pub(super) fn stream(self: &Arc<Self>, device: String, permit: Arc<Permit>) -> Response<Body> {
        if !self.has_room(&device) {
            return plain(StatusCode::TOO_MANY_REQUESTS);
        }
        let Some(client) = self.join(device) else { return plain(StatusCode::UNAUTHORIZED) };
        permit.stays.store(true, Ordering::Release);
        let (feed, events) = channel(1);
        let hub = self.clone();
        tokio::spawn(async move {
            let why = tokio::select! {
                why = hub.feed(&client, &feed) => why,
                () = client.gone.notified() => client.why.load(Ordering::Acquire),
            };
            hub.leave(&client);
            push(&feed, format!("event: close\ndata: {why}\n\n"), Duration::from_secs(1)).await;
            drop(permit);
        });
        let mut response = Response::new(Body::new(Feed(events)));
        // No browser waits for more of this kind before it hands it on.
        response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
        response
    }

    async fn feed(&self, client: &Client, feed: &Sender<Bytes>) -> u16 {
        let (times, totals) = (self.opening.times, &self.opening.totals);
        if !push(feed, format!("event: open\ndata: {}\n\n", client.id), times.silent).await {
            return GONE;
        }
        let mut ping = tokio::time::interval(times.ping);
        loop {
            tokio::select! {
                () = feed.closed() => return GONE,
                () = client.more.notified() => while let Some(text) = client.next(totals) {
                    // JSON has no line breaks of its own.
                    if !push(feed, format!("data: {text}\n\n"), times.silent).await {
                        return GONE;
                    }
                },
                _ = ping.tick() => {
                    // The page answers this with an empty request.
                    if client.is_silent(times.silent) {
                        return SILENT;
                    }
                    if !push(feed, format!("event: pulse\ndata: {}\n\n", self.pulse()), times.silent).await {
                        return GONE;
                    }
                }
            }
        }
    }

    pub(super) async fn say(&self, client: &str, request: Request<Body>, device: &str) -> Response<Body> {
        let client = client.parse().ok().and_then(|id: u64| lock(&self.clients).get(&id).cloned());
        let Some(client) = client.filter(|client| client.device == device) else { return plain(StatusCode::GONE) };
        let times = self.opening.times;
        let body = axum::body::to_bytes(request.into_body(), MESSAGES * (MOST_IN + 1));
        let Ok(body) = tokio::time::timeout(times.head, body).await else { return plain(StatusCode::REQUEST_TIMEOUT) };
        let Some(text) = body.as_ref().ok().and_then(|body| std::str::from_utf8(body).ok()) else {
            client.close(TOO_MUCH);
            return plain(StatusCode::PAYLOAD_TOO_LARGE);
        };
        client.hear();
        // It is so after a while, whether the script listens or not.
        let _ = self.ready.subscribe().wait_for(|ready| *ready).await;
        for message in text.lines() {
            if let Err(why) = self.take(&client, message) {
                client.close(why);
                break;
            }
        }
        plain(StatusCode::NO_CONTENT)
    }
}
