//! Network faults: closing the connection, cutting a body short, and slow bodies.

use crate::config::Network;
use crate::metrics::{Metrics, NetFault};
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderValue, header};
use axum::response::Response;
use futures_util::stream;
use std::io;
use std::time::Duration;

/// Ticks per second when throttling: small enough to look smooth, large enough to be cheap.
const TICKS_PER_SEC: u64 = 20;
const MAX_CHUNK: usize = 64 * 1024;
const FLUSH_PAUSE: Duration = Duration::from_millis(20);

fn broken(kind: io::ErrorKind, msg: &'static str) -> io::Error {
    io::Error::new(kind, msg)
}

/// Applies the network faults in `net` to a finished response, and says which one.
/// `roll` is a random number in [0, 1) that picks the fault.
pub async fn shape(resp: Response, net: &Network, m: &Metrics, roll: f64) -> (Response, Option<NetFault>) {
    let reset = roll < net.reset_rate;
    let truncate = !reset && roll < net.reset_rate + net.truncate_rate;
    if !reset && !truncate && net.bytes_per_sec == 0 {
        return (resp, None);
    }

    if reset {
        // The body fails before its first byte, so the server closes the connection
        // without sending a response: the client sees an empty reply.
        m.fault(NetFault::Reset);
        let err = stream::once(async { Err::<Bytes, _>(broken(io::ErrorKind::ConnectionReset, "injected reset")) });
        return (Response::new(Body::from_stream(err)), Some(NetFault::Reset));
    }

    let (mut parts, body) = resp.into_parts();
    // Bodies here are already in memory, so this does not wait.
    let bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
    // The full length is announced, so a cut-off body is detectable as incomplete.
    parts.headers.insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));

    let send = if truncate {
        m.fault(NetFault::Truncated);
        bytes.slice(..bytes.len() / 2)
    } else {
        bytes
    };
    let bps = net.bytes_per_sec;
    if bps > 0 {
        m.fault(NetFault::Throttled);
    }
    let chunks = chunked(send, bps);
    let body = stream::unfold((chunks.into_iter(), truncate), move |(mut it, cut)| async move {
        match it.next() {
            Some(c) => {
                if bps > 0 {
                    tokio::time::sleep(Duration::from_secs_f64(c.len() as f64 / bps as f64)).await;
                }
                Some((Ok::<Bytes, io::Error>(c), (it, cut)))
            }
            None if cut => {
                // Give the server a chance to flush what was sent so far before the
                // connection drops; otherwise the client may see nothing at all.
                tokio::time::sleep(FLUSH_PAUSE).await;
                Some((Err(broken(io::ErrorKind::UnexpectedEof, "injected truncation")), (it, false)))
            }
            None => None,
        }
    });
    let fault = if truncate { NetFault::Truncated } else { NetFault::Throttled };
    (Response::from_parts(parts, Body::from_stream(body)), Some(fault))
}

fn chunk_size(bytes_per_sec: u64) -> usize {
    if bytes_per_sec == 0 { MAX_CHUNK } else { ((bytes_per_sec / TICKS_PER_SEC) as usize).clamp(1, MAX_CHUNK) }
}

fn chunked(bytes: Bytes, bytes_per_sec: u64) -> Vec<Bytes> {
    let size = chunk_size(bytes_per_sec);
    (0..bytes.len()).step_by(size).map(|i| bytes.slice(i..(i + size).min(bytes.len()))).collect()
}
