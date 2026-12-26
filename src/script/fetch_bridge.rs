// ============================================================
//  script/fetch_bridge.rs  —  Broker-mediated fetch() records
// ============================================================
//
//  A confined Renderer has no network. When a Document runs inside the
//  sandboxed Renderer worker, `fetch()` records what script asked for here and
//  returns a pending promise. The worker forwards each record to the Broker
//  over IPC; the Broker re-derives every security decision against the
//  committed document and sends back an already filtered response (or a
//  rejection), which settles the promise.
//
//  Nothing in this file is a security boundary. It is bookkeeping for the
//  untrusted side: request ids, the page's in-flight bound, AbortSignal
//  handling and stale-answer suppression.

use std::rc::Rc;

use crate::ipc::{IpcFetchCredentials, IpcFetchMode, IpcFetchRedirect, IpcFetchResponseType};
use crate::net::fetch::{FetchError, FetchId, HeaderMap, MAX_IN_FLIGHT_FETCHES};
use crate::net::Url;

use super::host::{
    AbortState, Body, RequestCredentials, RequestData, RequestMode, ResponseData, ResponseType,
};
use crate::fetch_redirect_policy::FetchRedirectMode;

use super::promise::PromiseRef;

/// One `fetch()` waiting to be sent to the Broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgedFetchRequest {
    pub fetch_id: FetchId,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub mode: IpcFetchMode,
    pub credentials: IpcFetchCredentials,
    pub redirect: IpcFetchRedirect,
    pub referrer: String,
    pub referrer_policy: String,
    pub integrity: String,
}

/// A response the Broker has already filtered for script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgedFetchResponse {
    pub url: String,
    pub status: u16,
    pub status_text: String,
    pub response_type: IpcFetchResponseType,
    pub redirected: bool,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

/// What the runtime keeps for one bridged request.
#[derive(Debug)]
pub(crate) struct BridgedPending {
    pub(crate) promise: PromiseRef,
    pub(crate) signal: Option<Rc<AbortState>>,
    pub(crate) request_url: Url,
}

/// Renderer-side registry of Broker-mediated `fetch()` calls.
#[derive(Debug)]
pub struct RendererFetchBridge {
    next_id: FetchId,
    pending: Vec<(FetchId, BridgedPending)>,
    outbox: Vec<BridgedFetchRequest>,
    aborts: Vec<FetchId>,
    limit: usize,
}

impl Default for RendererFetchBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl RendererFetchBridge {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            pending: Vec::new(),
            outbox: Vec::new(),
            aborts: Vec::new(),
            limit: MAX_IN_FLIGHT_FETCHES,
        }
    }

    /// Record a request and queue it for the Broker. Fails when the page
    /// already has [`MAX_IN_FLIGHT_FETCHES`] requests waiting for an answer.
    pub(crate) fn start(
        &mut self,
        request: &RequestData,
        promise: PromiseRef,
    ) -> Result<FetchId, FetchError> {
        if self.pending.len() >= self.limit {
            return Err(FetchError::TooManyRequests);
        }
        let id = self.next_id;
        if id == 0 || id == FetchId::MAX {
            return Err(FetchError::TooManyRequests);
        }
        self.next_id += 1;
        let headers = request
            .headers
            .borrow()
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let body = if request.body.present() {
            Some(request.body.peek().unwrap_or_default())
        } else {
            None
        };
        self.outbox.push(BridgedFetchRequest {
            fetch_id: id,
            method: request.method.as_str().to_string(),
            url: request.url.to_string(),
            headers,
            body,
            mode: match request.mode {
                RequestMode::Cors => IpcFetchMode::Cors,
                RequestMode::SameOrigin => IpcFetchMode::SameOrigin,
                RequestMode::NoCors => IpcFetchMode::NoCors,
            },
            credentials: match request.credentials {
                RequestCredentials::SameOrigin => IpcFetchCredentials::SameOrigin,
                RequestCredentials::Omit => IpcFetchCredentials::Omit,
                RequestCredentials::Include => IpcFetchCredentials::Include,
            },
            redirect: match request.redirect {
                FetchRedirectMode::Follow => IpcFetchRedirect::Follow,
                FetchRedirectMode::Error => IpcFetchRedirect::Error,
                FetchRedirectMode::Manual => IpcFetchRedirect::Manual,
            },
            referrer: request.referrer.as_str(),
            referrer_policy: request
                .referrer_policy
                .map(|policy| policy.as_str().to_string())
                .unwrap_or_default(),
            integrity: request.integrity.clone(),
        });
        self.pending.push((
            id,
            BridgedPending {
                promise,
                signal: request.signal.clone(),
                request_url: request.url.clone(),
            },
        ));
        Ok(id)
    }

    /// Requests recorded since the last call, oldest first.
    pub fn take_outbox(&mut self) -> Vec<BridgedFetchRequest> {
        std::mem::take(&mut self.outbox)
    }

    /// Ids whose answers script no longer wants, oldest first.
    pub fn take_aborts(&mut self) -> Vec<FetchId> {
        std::mem::take(&mut self.aborts)
    }

    /// Claim a pending request for its answer. Unknown ids (stale or already
    /// aborted) return `None` and the answer is dropped.
    pub(crate) fn take(&mut self, id: FetchId) -> Option<BridgedPending> {
        let index = self
            .pending
            .iter()
            .position(|(pending, _)| *pending == id)?;
        Some(self.pending.remove(index).1)
    }

    /// Claim every request whose signal has aborted. Unsent requests are
    /// dropped from the outbox; sent ones are queued for a Broker abort.
    pub(crate) fn take_aborted(&mut self, now_ms: f64) -> Vec<BridgedPending> {
        let mut taken = Vec::new();
        let mut index = 0;
        while index < self.pending.len() {
            let aborted = self.pending[index]
                .1
                .signal
                .as_ref()
                .is_some_and(|signal| signal.aborted_at(now_ms));
            if aborted {
                let (id, pending) = self.pending.remove(index);
                self.retire(id);
                taken.push(pending);
            } else {
                index += 1;
            }
        }
        taken
    }

    /// Drop everything, e.g. when the document cancels all of its tasks.
    /// The promises go with the records so nothing can settle them later.
    pub(crate) fn clear(&mut self) {
        let ids: Vec<FetchId> = self.pending.drain(..).map(|(id, _)| id).collect();
        for id in ids {
            self.retire(id);
        }
    }

    fn retire(&mut self, id: FetchId) {
        let before = self.outbox.len();
        self.outbox.retain(|queued| queued.fetch_id != id);
        if self.outbox.len() == before {
            self.aborts.push(id);
        }
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// True while a pending request is watched by an AbortSignal, so the
    /// driver keeps giving the document turns in which a timeout can fire.
    pub fn has_signal_watched_request(&self) -> bool {
        self.pending
            .iter()
            .any(|(_, pending)| pending.signal.is_some())
    }
}

/// Build the script-visible Response for a Broker-filtered answer. Opaque
/// answers never carry internal state; the Broker enforces that on the wire
/// and this constructor does not trust it either.
pub(crate) fn bridged_response_data(
    response: BridgedFetchResponse,
    request_url: &Url,
) -> ResponseData {
    let mut headers = HeaderMap::new();
    let response_type = match response.response_type {
        IpcFetchResponseType::Basic => ResponseType::Basic,
        IpcFetchResponseType::Cors => ResponseType::Cors,
        IpcFetchResponseType::Opaque => ResponseType::Opaque,
        IpcFetchResponseType::OpaqueRedirect => ResponseType::OpaqueRedirect,
    };
    if response.response_type.is_opaque() {
        return ResponseData {
            url: request_url.clone(),
            status: 0,
            status_text: String::new(),
            headers: super::host::immutable_headers_ref(headers),
            body: Body::absent(),
            redirected: false,
            response_type,
        };
    }
    for (name, value) in &response.headers {
        if HeaderMap::normalize_name(name).is_ok() && HeaderMap::normalize_value(value).is_ok() {
            headers.append_raw(name, value);
        }
    }
    headers.delete("set-cookie");
    headers.delete("set-cookie2");
    let url = Url::parse(&response.url).unwrap_or_else(|_| request_url.clone());
    ResponseData {
        url,
        status: response.status,
        status_text: response.status_text,
        headers: super::host::immutable_headers_ref(headers),
        body: match response.body {
            Some(bytes) if !super::host::is_null_body_status(response.status) => Body::new(bytes),
            _ => Body::absent(),
        },
        redirected: response.redirected,
        response_type,
    }
}
