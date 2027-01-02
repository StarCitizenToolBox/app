//! The page's files, out of the package: a name either is one of them or there
//! is nothing. No path ever reaches the file system.

use super::{Permit, plain};
use crate::package::{Package, is_plain_path};
use axum::body::{Body, Bytes, HttpBody};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode, header};
use hyper::body::{Frame, SizeHint};
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll, ready};
use tokio::task::{JoinHandle, spawn_blocking};

/// What is packed together is read together.
const PIECE: u64 = 1 << 20;

/// A part of a file, read from the package piece by piece as it is sent, and
/// not on the server's thread.
struct Pieces {
    package: Arc<Package>,
    permit: Arc<Permit>,
    name: String,
    left: Range<u64>,
    next: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
}

impl HttpBody for Pieces {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<std::io::Result<Frame<Bytes>>>> {
        if self.left.is_empty() {
            return Poll::Ready(None);
        }
        let (package, name, at) = (self.package.clone(), self.name.clone(), self.left.start);
        let length = (PIECE - at % PIECE).min(self.left.end - at);
        let next = self.next.get_or_insert_with(|| spawn_blocking(move || package.part(&name, at, length)));
        let piece = ready!(Pin::new(next).poll(cx)).map_err(std::io::Error::other).flatten();
        (self.next, self.left.start) = (None, at + length);
        self.permit.moved.store(true, Ordering::Release);
        Poll::Ready(Some(piece.map(|piece| Frame::data(piece.into()))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left.end - self.left.start)
    }
}

pub(super) fn answer(package: &Arc<Package>, path: &str, headers: &HeaderMap, permit: Arc<Permit>) -> Response<Body> {
    let name = if path == "/" { "index.html" } else { path.strip_prefix('/').unwrap_or_default() };
    // Nothing is decoded: what has a `%` in it is no name of ours.
    let name = Some(format!("web/{name}")).filter(|name| is_plain_path(name));
    let found = name.and_then(|name| Some((package.size_of(&name)?, name)));
    let Some((length, name)) = found else { return plain(StatusCode::NOT_FOUND) };
    let kind = kind(&name);
    // Safari plays nothing that it can't ask for in parts.
    let range = headers.get(header::RANGE).and_then(|range| part(range.to_str().ok()?, length));
    let left = range.clone().unwrap_or(0..length);
    let mut response = Response::new(Body::new(Pieces { package: package.clone(), permit, name, left, next: None }));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(range) = range {
        if let Ok(value) = HeaderValue::from_str(&format!("bytes {}-{}/{length}", range.start, range.end - 1)) {
            headers.insert(header::CONTENT_RANGE, value);
        }
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    response
}

/// One of the app's own.
pub(super) fn whole(name: &str, text: impl Into<Body>) -> Response<Body> {
    let mut response = Response::new(text.into());
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind(name)));
    response
}

/// One of the app's own pages, with its words.
pub(super) fn filled(name: &str, page: &str, words: &[(&str, String)]) -> Response<Body> {
    let mut page = page.to_string();
    for (name, text) in words {
        let text = text.replace('&', "&amp;").replace('<', "&lt;").replace('"', "&quot;");
        page = page.replace(&format!("{{{name}}}"), &text);
    }
    whole(name, page)
}

/// `bytes=0-99`, `bytes=100-`. Anything else gets the whole file.
fn part(range: &str, length: u64) -> Option<Range<u64>> {
    let (start, end) = range.strip_prefix("bytes=")?.split_once('-')?;
    let start: u64 = start.parse().ok()?;
    let end = if end.is_empty() { length } else { end.parse::<u64>().ok()?.saturating_add(1).min(length) };
    (start < end).then_some(start..end)
}

fn kind(name: &str) -> &'static str {
    match name.rsplit_once('.').map_or("", |(_, end)| end) {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "webmanifest" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn parts_of_a_file() {
        let part = |range| super::part(range, 10);
        assert_eq!((part("bytes=0-3"), part("bytes=4-"), part("bytes=8-99")), (Some(0..4), Some(4..10), Some(8..10)));
        for whole in
            ["bytes=-3", "bytes=10-", "bytes=5-2", "bytes=0-1,4-5", "lines=0-3", "bytes=0-99999999999999999999999"]
        {
            assert_eq!(part(whole), None, "{whole}");
        }
    }
}
