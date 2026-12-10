//! Prefer-QUIC transport: try HTTP/3 first, fall back to HTTP/2.
//!
//! A configured preferred transport is attempted first. If it is absent, the
//! fallback is used directly. Failures that lead to a fallback are logged.
//! Constructing the preferred transport and the collector's protocol support
//! determine whether HTTP/3 can be attempted; this wrapper does not establish
//! which protocol a particular deployment successfully uses.

use crate::{ExportError, Transport};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DEFAULT_QUIC_COOLDOWN: Duration = Duration::from_secs(300);

/// Sends over `preferred` (QUIC) when present. An absent preferred transport or
/// a transport-layer QUIC failure falls back to `fallback` (HTTP/2) and cools
/// down QUIC for a bounded window; HTTP-level errors (5xx/429/401/403/4xx) do
/// not fall back across protocols.
pub struct PreferQuic<P: Transport, F: Transport> {
    preferred: Option<P>,
    fallback: F,
    cooldown: Duration,
    blocked_until: Mutex<Option<Instant>>,
}

impl<P: Transport, F: Transport> PreferQuic<P, F> {
    /// `preferred` is `None` when no QUIC transport could be constructed.
    pub fn new(preferred: Option<P>, fallback: F) -> Self {
        Self::with_cooldown(preferred, fallback, DEFAULT_QUIC_COOLDOWN)
    }

    fn with_cooldown(preferred: Option<P>, fallback: F, cooldown: Duration) -> Self {
        Self {
            preferred,
            fallback,
            cooldown,
            blocked_until: Mutex::new(None),
        }
    }

    fn quic_in_cooldown(&self) -> bool {
        let guard = self.blocked_until.lock().unwrap_or_else(|e| e.into_inner());
        guard.is_some_and(|until| Instant::now() < until)
    }

    fn trip_cooldown(&self) {
        let mut guard = self.blocked_until.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(Instant::now() + self.cooldown);
    }
}

impl<P: Transport + Sync, F: Transport + Sync> Transport for PreferQuic<P, F> {
    async fn send(&self, body: Vec<u8>) -> Result<(), ExportError> {
        if let Some(preferred) = &self.preferred {
            if !self.quic_in_cooldown() {
                match preferred.send(body.clone()).await {
                    Ok(()) => return Ok(()),
                    Err(ExportError::Transport(e)) => {
                        self.trip_cooldown();
                        tracing::warn!(error = %e, "QUIC transport failed; falling back to HTTP/2");
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        self.fallback.send(body).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Recorder {
        calls: AtomicUsize,
        mode: ResultMode,
    }
    #[derive(Clone, Copy)]
    enum ResultMode {
        Ok,
        TransportErr,
        HttpUnavailable,
    }
    impl Recorder {
        fn new(mode: ResultMode) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                mode,
            }
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }
    impl Transport for Recorder {
        async fn send(&self, _body: Vec<u8>) -> Result<(), ExportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.mode {
                ResultMode::Ok => Ok(()),
                ResultMode::TransportErr => Err(ExportError::Transport("quic unreachable".into())),
                ResultMode::HttpUnavailable => Err(ExportError::Unavailable("HTTP 503".into())),
            }
        }
    }

    struct AuthFailure {
        calls: AtomicUsize,
    }
    impl Transport for AuthFailure {
        async fn send(&self, _body: Vec<u8>) -> Result<(), ExportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(ExportError::Authentication(403))
        }
    }

    #[tokio::test]
    async fn authentication_and_http_unavailable_do_not_fall_back_to_http2() {
        let auth = PreferQuic::new(
            Some(AuthFailure {
                calls: AtomicUsize::new(0),
            }),
            Recorder::new(ResultMode::Ok),
        );
        assert!(matches!(
            auth.send(vec![1, 2, 3]).await,
            Err(ExportError::Authentication(403))
        ));
        assert_eq!(auth.fallback.calls(), 0);

        let unavail = PreferQuic::new(
            Some(Recorder::new(ResultMode::HttpUnavailable)),
            Recorder::new(ResultMode::Ok),
        );
        assert!(matches!(
            unavail.send(vec![1, 2, 3]).await,
            Err(ExportError::Unavailable(_))
        ));
        assert_eq!(unavail.preferred.as_ref().unwrap().calls(), 1);
        assert_eq!(unavail.fallback.calls(), 0);
    }

    #[tokio::test]
    async fn prefers_quic_when_it_succeeds() {
        let t = PreferQuic::new(
            Some(Recorder::new(ResultMode::Ok)),
            Recorder::new(ResultMode::Ok),
        );
        t.send(vec![1, 2, 3]).await.unwrap();
        assert_eq!(t.preferred.as_ref().unwrap().calls(), 1);
        assert_eq!(t.fallback.calls(), 0, "fallback untouched when QUIC works");
    }

    #[tokio::test]
    async fn falls_back_to_http2_on_transport_error_with_cooldown() {
        let t = PreferQuic::with_cooldown(
            Some(Recorder::new(ResultMode::TransportErr)),
            Recorder::new(ResultMode::Ok),
            Duration::from_secs(60),
        );
        t.send(vec![1, 2, 3]).await.unwrap();
        t.send(vec![4, 5, 6]).await.unwrap();
        assert_eq!(
            t.preferred.as_ref().unwrap().calls(),
            1,
            "second send skips QUIC during sticky cooldown"
        );
        assert_eq!(t.fallback.calls(), 2);

        // Once cooldown has elapsed, QUIC is probed again.
        let zero_cd = PreferQuic::with_cooldown(
            Some(Recorder::new(ResultMode::TransportErr)),
            Recorder::new(ResultMode::Ok),
            Duration::ZERO,
        );
        zero_cd.send(vec![1]).await.unwrap();
        zero_cd.send(vec![2]).await.unwrap();
        assert_eq!(zero_cd.preferred.as_ref().unwrap().calls(), 2);
    }

    #[tokio::test]
    async fn uses_http2_directly_when_no_quic() {
        let t: PreferQuic<Recorder, Recorder> =
            PreferQuic::new(None, Recorder::new(ResultMode::Ok));
        t.send(vec![1, 2, 3]).await.unwrap();
        assert_eq!(t.fallback.calls(), 1);
    }
}
