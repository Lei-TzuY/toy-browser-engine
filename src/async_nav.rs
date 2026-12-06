//! Asynchronous non-blocking top-level navigation state machine for the
//! Browser (Broker) process.
//!
//! Offloads blocking `ResourceLoader::fetch_once` transport I/O onto a short-lived
//! worker thread so the 60 Hz UI event loop never stalls on slow or unavailable
//! servers, while keeping `NavigationNetwork`'s CookieJar, HSTS cache, SameSite
//! classification, and `RedirectPlanner` strictly Broker-owned between hops.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;

use crate::cookie_same_site::SameSiteRequestContext;
use crate::net::{FetchError, FetchRequest, FetchResponse, LoadError, ResourceLoader, Url};
use crate::redirect_policy::RedirectPlanner;

/// Outcome of polling an in-flight [`AsyncNavigationState`].
#[derive(Debug)]
pub enum AsyncNavOutcome {
    /// Background transport I/O is still in progress.
    Pending,
    /// Document committed cleanly and history updated (if not a reload).
    Committed(Url),
    /// Navigation failed without altering history or displacing the active page.
    Failed { url: Url, error: LoadError },
}

/// Stateful per-tab handle tracking an asynchronous top-level navigation.
///
/// Dropping this handle automatically cancels interest in any late response:
/// background threads send into an unbound channel that cleanly disconnects.
pub struct AsyncNavigationState {
    pub(crate) id: u64,
    pub(crate) target_url: Url,
    pub(crate) is_reload: bool,
    pub(crate) planner: RedirectPlanner,
    pub(crate) hop_context: SameSiteRequestContext,
    pub(crate) current_request: FetchRequest,
    pub(crate) rx: Receiver<Result<FetchResponse, FetchError>>,
}

impl AsyncNavigationState {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn target_url(&self) -> &Url {
        &self.target_url
    }

    pub fn is_reload(&self) -> bool {
        self.is_reload
    }

    pub(crate) fn spawn_hop(
        loader: Arc<dyn ResourceLoader>,
        request: FetchRequest,
    ) -> Receiver<Result<FetchResponse, FetchError>> {
        let (tx, rx) = mpsc::channel();
        let _ = thread::Builder::new()
            .name("tbe-nav-hop".to_string())
            .spawn(move || {
                let res = loader.fetch_once(&request);
                let _ = tx.send(res);
            });
        rx
    }

    pub(crate) fn try_recv_hop(&self) -> Option<Result<FetchResponse, FetchError>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                Some(Err(FetchError::Io("navigation worker channel disconnected".into())))
            }
        }
    }
}

pub(crate) fn conservative_same_site_url(source: &Url, target: &Url) -> bool {
    source.scheme() == target.scheme() && source.host().eq_ignore_ascii_case(target.host())
}
