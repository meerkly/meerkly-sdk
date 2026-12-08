//! Splicing with an end.
//!
//! [`meerkly_protocol::splice`] finishes only when *both* directions have. When
//! the gateway hangs up a tunnel and the target never closes its side, the
//! splice waits for ever and the QUIC stream is never released. The gateway
//! grants only so many concurrent streams, so an exit that leaks them stops
//! accepting tunnels at all while still looking connected: on 2026-12-07 two
//! exits did exactly that in the middle of a customer's burst. The gateway
//! learned the same rule on 2026-12-04; this is its exit-side twin.
//!
//! So a tunnel is also over when nothing has moved for a while: soon once either
//! side has hung up, and much later while both are open, which is what catches a
//! peer that vanished without saying so.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Silence allowed after one side has hung up. Long enough for a target still
/// preparing its answer to a client that half-closes after sending its request.
const HALF_CLOSED_IDLE: Duration = Duration::from_secs(120);
/// Silence allowed while both sides are open.
const OPEN_IDLE: Duration = Duration::from_secs(30 * 60);

/// Copy both ways until both sides are done, or the tunnel has gone quiet.
pub async fn splice<A, B>(a: &mut A, b: &mut B) -> io::Result<(u64, u64)>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    splice_within(a, b, HALF_CLOSED_IDLE, OPEN_IDLE).await
}

async fn splice_within<A, B>(
    a: &mut A,
    b: &mut B,
    half_closed_idle: Duration,
    open_idle: Duration,
) -> io::Result<(u64, u64)>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let activity = Activity::new();
    let mut a = Watched { inner: a, activity: &activity };
    let mut b = Watched { inner: b, activity: &activity };
    tokio::select! {
        result = meerkly_protocol::splice(&mut a, &mut b) => result,
        () = activity.gone_quiet(half_closed_idle, open_idle) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "tunnel went quiet without both sides closing",
        )),
    }
}

struct Activity {
    started: Instant,
    /// Milliseconds after `started` that a byte or a hang-up was last seen.
    last_ms: AtomicU64,
    half_closed: AtomicBool,
}

impl Activity {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            last_ms: AtomicU64::new(0),
            half_closed: AtomicBool::new(false),
        }
    }

    fn touch(&self) {
        self.last_ms
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    async fn gone_quiet(&self, half_closed_idle: Duration, open_idle: Duration) {
        loop {
            let last = Duration::from_millis(self.last_ms.load(Ordering::Relaxed));
            let quiet = self.started.elapsed().saturating_sub(last);
            let allowed = if self.half_closed.load(Ordering::Relaxed) {
                half_closed_idle
            } else {
                open_idle
            };
            if quiet >= allowed {
                return;
            }
            // Never past the shorter limit: a hang-up can shorten the allowance
            // while this sleeps.
            tokio::time::sleep((allowed - quiet).min(half_closed_idle)).await;
        }
    }
}

/// Notes when bytes move through `inner`, and when it reaches EOF.
struct Watched<'a, S> {
    inner: &'a mut S,
    activity: &'a Activity,
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<'_, S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let had_room = buf.remaining() > 0;
        let poll = Pin::new(&mut *this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            if had_room && buf.filled().len() == before {
                this.activity.half_closed.store(true, Ordering::Relaxed);
            }
            this.activity.touch();
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<'_, S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut *this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(_)) = &poll {
            this.activity.touch();
        }
        poll
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

    const SHORT: Duration = Duration::from_millis(100);
    const LONG: Duration = Duration::from_secs(60);

    /// The incident: the customer is gone and the target never closes.
    #[tokio::test]
    async fn ends_when_the_client_hangs_up_and_the_target_never_does() {
        let (client, mut near) = duplex(64);
        let (mut far, _target) = duplex(64);
        drop(client);
        let ended = tokio::time::timeout(
            Duration::from_secs(5),
            splice_within(&mut near, &mut far, SHORT, LONG),
        )
        .await
        .expect("the tunnel ends by itself");
        assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn a_half_closed_client_still_gets_a_response_that_keeps_moving() {
        let (mut client, mut near) = duplex(64);
        let (mut far, mut target) = duplex(64);
        let tunnel =
            tokio::spawn(async move { splice_within(&mut near, &mut far, SHORT * 3, LONG).await });
        client.shutdown().await.unwrap();
        for _ in 0..8 {
            tokio::time::sleep(SHORT).await;
            target.write_all(b"x").await.unwrap();
        }
        drop(target);
        let mut got = Vec::new();
        client.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"xxxxxxxx");
        assert_eq!(tunnel.await.unwrap().unwrap(), (0, 8));
    }

    #[tokio::test]
    async fn an_idle_tunnel_with_both_sides_open_is_left_alone() {
        let (_client, mut near) = duplex(64);
        let (mut far, _target) = duplex(64);
        let running = splice_within(&mut near, &mut far, SHORT, LONG);
        assert!(tokio::time::timeout(SHORT * 5, running).await.is_err());
    }
}
