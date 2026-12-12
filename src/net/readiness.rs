// ============================================================
//  net/readiness.rs — completion-aware public network wrappers
// ============================================================
//
// A worker can send a completion and exit in the narrow window between a
// caller's `poll()` and `is_busy()`. The raw threaded backend owns the socket
// and worker lifecycle; this module strengthens only the public readiness
// contract so an already-produced answer cannot be mistaken for an idle
// network.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use super::fetch_core::{
    check_backend_admission, FetchCompletion, FetchError, FetchId, FetchRequest, NetworkBackend,
    MAX_BACKEND_ADMISSIONS,
};
use super::{fetch_core, ResourceLoader};

/// Adds a small ready queue around a backend so a completion remains observable
/// across the `poll()` -> `is_busy()` boundary.
///
/// `is_busy()` drains once before asking the inner backend and, after observing
/// the inner backend idle, drains once more. A worker sends its completion
/// before it exits, so if it transitions from running to finished between those
/// observations the final poll must see that completion.
struct CompletionAware<N> {
    inner: N,
    ready: RefCell<Vec<FetchCompletion>>,
    active: RefCell<HashSet<FetchId>>,
}

impl<N: NetworkBackend> CompletionAware<N> {
    fn new(inner: N) -> Self {
        Self {
            inner,
            ready: RefCell::new(Vec::new()),
            active: RefCell::new(HashSet::new()),
        }
    }

    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        {
            let active = self.active.borrow();
            check_backend_admission(
                id,
                active.contains(&id),
                active.len(),
                MAX_BACKEND_ADMISSIONS,
            )?;
        }
        self.inner.start(id, request)?;
        self.active.borrow_mut().insert(id);
        Ok(())
    }

    fn collect_ready(&self) {
        let arrivals = self.inner.poll();
        let active = self.active.borrow();
        let mut ready = self.ready.borrow_mut();
        for completion in arrivals {
            if active.contains(&completion.id) && !ready.iter().any(|c| c.id == completion.id) {
                ready.push(completion);
            }
        }
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        self.collect_ready();
        let ready = std::mem::take(&mut *self.ready.borrow_mut());
        let mut active = self.active.borrow_mut();
        ready.into_iter().filter(|c| active.remove(&c.id)).collect()
    }

    fn cancel(&self, id: FetchId) {
        if !self.active.borrow_mut().remove(&id) {
            return;
        }
        let mut ready = self.ready.borrow_mut();
        let before = ready.len();
        ready.retain(|completion| completion.id != id);
        let removed_from_ready = ready.len() != before;
        drop(ready);
        if !removed_from_ready {
            self.inner.cancel(id);
        }
    }

    fn is_busy(&self) -> bool {
        self.collect_ready();
        if !self.ready.borrow().is_empty() {
            return true;
        }
        if self.inner.is_busy() {
            return true;
        }

        // The inner backend reported idle. If a worker sent and exited after
        // the first poll, worker exit necessarily happened after the send, so
        // one final drain closes that race without sleeps or guessed delays.
        self.collect_ready();
        !self.ready.borrow().is_empty()
    }

    fn wait(&self, timeout: Duration) -> bool {
        if !self.ready.borrow().is_empty() {
            true
        } else {
            self.inner.wait(timeout)
        }
    }
}

/// Worker backend that deliberately performs one `ResourceLoader::fetch_once`
/// exchange per started request.
///
/// This is kept separate from the legacy redirect-following core so adding the
/// single-hop capability cannot silently change existing `ThreadedNetwork::new`
/// callers. Redirect orchestration can opt in explicitly and observe 3xx
/// responses while keeping blocking I/O off the browser thread.
struct SingleHopCore {
    loader: Arc<dyn ResourceLoader>,
    sender: Sender<FetchCompletion>,
    receiver: Receiver<FetchCompletion>,
    ready: RefCell<Vec<FetchCompletion>>,
    in_flight: RefCell<HashSet<FetchId>>,
    cancelled: RefCell<HashSet<FetchId>>,
    workers: RefCell<Vec<JoinHandle<()>>>,
}

impl SingleHopCore {
    fn new(loader: Arc<dyn ResourceLoader>) -> Self {
        let (sender, receiver) = channel();
        Self {
            loader,
            sender,
            receiver,
            ready: RefCell::new(Vec::new()),
            in_flight: RefCell::new(HashSet::new()),
            cancelled: RefCell::new(HashSet::new()),
            workers: RefCell::new(Vec::new()),
        }
    }

    fn reap(&self) {
        self.workers
            .borrow_mut()
            .retain(|handle| !handle.is_finished());
    }
}

impl NetworkBackend for SingleHopCore {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        self.reap();
        {
            let owned = self.in_flight.borrow();
            check_backend_admission(
                id,
                owned.contains(&id),
                owned.len().max(self.workers.borrow().len()),
                MAX_BACKEND_ADMISSIONS,
            )?;
        }
        let loader = self.loader.clone();
        let sender = self.sender.clone();
        let worker = std::thread::Builder::new()
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    loader.fetch_once(&request)
                }))
                .unwrap_or_else(|_| Err(FetchError::Io("transport worker panicked".into())));
                let _ = sender.send(FetchCompletion { id, result });
            })
            .map_err(|err| FetchError::Io(err.to_string()))?;
        self.in_flight.borrow_mut().insert(id);
        self.workers.borrow_mut().push(worker);
        Ok(())
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        self.reap();
        let mut arrived = std::mem::take(&mut *self.ready.borrow_mut());
        arrived.extend(self.receiver.try_iter());
        let mut in_flight = self.in_flight.borrow_mut();
        let mut cancelled = self.cancelled.borrow_mut();
        arrived
            .into_iter()
            .filter(|completion| {
                let owned = in_flight.remove(&completion.id);
                let was_cancelled = cancelled.remove(&completion.id);
                owned && !was_cancelled
            })
            .collect()
    }

    fn cancel(&self, id: FetchId) {
        let mut ready = self.ready.borrow_mut();
        let before = ready.len();
        ready.retain(|completion| completion.id != id);
        let removed_from_ready = ready.len() != before;
        drop(ready);
        if removed_from_ready {
            self.in_flight.borrow_mut().remove(&id);
            self.cancelled.borrow_mut().remove(&id);
            return;
        }
        if self.in_flight.borrow().contains(&id) {
            self.cancelled.borrow_mut().insert(id);
        }
    }

    fn is_busy(&self) -> bool {
        self.reap();
        !self.workers.borrow().is_empty() || !self.ready.borrow().is_empty()
    }

    fn wait(&self, timeout: Duration) -> bool {
        match self.receiver.recv_timeout(timeout) {
            Ok(completion) => {
                self.ready.borrow_mut().push(completion);
                true
            }
            Err(_) => false,
        }
    }
}

enum ThreadedBackend {
    Follow(CompletionAware<fetch_core::ThreadedNetwork>),
    SingleHop(CompletionAware<SingleHopCore>),
}

impl ThreadedBackend {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        match self {
            ThreadedBackend::Follow(backend) => backend.start(id, request),
            ThreadedBackend::SingleHop(backend) => backend.start(id, request),
        }
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        match self {
            ThreadedBackend::Follow(backend) => backend.poll(),
            ThreadedBackend::SingleHop(backend) => backend.poll(),
        }
    }

    fn cancel(&self, id: FetchId) {
        match self {
            ThreadedBackend::Follow(backend) => backend.cancel(id),
            ThreadedBackend::SingleHop(backend) => backend.cancel(id),
        }
    }

    fn is_busy(&self) -> bool {
        match self {
            ThreadedBackend::Follow(backend) => backend.is_busy(),
            ThreadedBackend::SingleHop(backend) => backend.is_busy(),
        }
    }

    fn wait(&self, timeout: Duration) -> bool {
        match self {
            ThreadedBackend::Follow(backend) => backend.wait(timeout),
            ThreadedBackend::SingleHop(backend) => backend.wait(timeout),
        }
    }
}

/// Public threaded backend with race-free ready/busy observation.
pub struct ThreadedNetwork {
    backend: ThreadedBackend,
}

impl ThreadedNetwork {
    /// Create the legacy redirect-following threaded backend.
    pub fn new(loader: Arc<dyn ResourceLoader>) -> Self {
        Self {
            backend: ThreadedBackend::Follow(CompletionAware::new(
                fetch_core::ThreadedNetwork::new(loader),
            )),
        }
    }

    /// Create a threaded backend that performs exactly one loader exchange.
    ///
    /// HTTP 301/302/303/307/308 responses remain visible to the caller instead
    /// of being consumed inside the loader. This is the asynchronous primitive
    /// used by higher redirect layers that need to run Cookie/HSTS/referrer
    /// policy between hops.
    pub fn new_single_hop(loader: Arc<dyn ResourceLoader>) -> Self {
        Self {
            backend: ThreadedBackend::SingleHop(CompletionAware::new(SingleHopCore::new(loader))),
        }
    }
}

impl NetworkBackend for ThreadedNetwork {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        self.backend.start(id, request)
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        self.backend.poll()
    }

    fn cancel(&self, id: FetchId) {
        self.backend.cancel(id);
    }

    fn is_busy(&self) -> bool {
        self.backend.is_busy()
    }

    fn wait(&self, timeout: Duration) -> bool {
        self.backend.wait(timeout)
    }
}

/// Routing core for the opt-in one-hop mode.
///
/// Local/file/demo requests retain the established browser-thread path. Only
/// HTTP(S) requests go to the one-hop worker, matching the routing contract of
/// the legacy DefaultNetwork while making intermediate HTTP redirects visible.
struct SingleHopDefaultCore {
    local: fetch_core::LocalNetwork,
    threaded: SingleHopCore,
}

impl SingleHopDefaultCore {
    fn new(loader: Arc<dyn ResourceLoader>) -> Self {
        Self {
            local: fetch_core::LocalNetwork::new(loader.clone()),
            threaded: SingleHopCore::new(loader),
        }
    }
}

impl NetworkBackend for SingleHopDefaultCore {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        match request.url.scheme() {
            "http" | "https" => self.threaded.start(id, request),
            _ => self.local.start(id, request),
        }
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        let mut completions = self.local.poll();
        completions.extend(self.threaded.poll());
        completions
    }

    fn cancel(&self, id: FetchId) {
        self.local.cancel(id);
        self.threaded.cancel(id);
    }

    fn is_busy(&self) -> bool {
        self.local.is_busy() || self.threaded.is_busy()
    }

    fn wait(&self, timeout: Duration) -> bool {
        !self.local.is_busy() && self.threaded.wait(timeout)
    }
}

enum DefaultBackend {
    Follow(CompletionAware<fetch_core::DefaultNetwork>),
    SingleHop(CompletionAware<SingleHopDefaultCore>),
}

impl DefaultBackend {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        match self {
            DefaultBackend::Follow(backend) => backend.start(id, request),
            DefaultBackend::SingleHop(backend) => backend.start(id, request),
        }
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        match self {
            DefaultBackend::Follow(backend) => backend.poll(),
            DefaultBackend::SingleHop(backend) => backend.poll(),
        }
    }

    fn cancel(&self, id: FetchId) {
        match self {
            DefaultBackend::Follow(backend) => backend.cancel(id),
            DefaultBackend::SingleHop(backend) => backend.cancel(id),
        }
    }

    fn is_busy(&self) -> bool {
        match self {
            DefaultBackend::Follow(backend) => backend.is_busy(),
            DefaultBackend::SingleHop(backend) => backend.is_busy(),
        }
    }

    fn wait(&self, timeout: Duration) -> bool {
        match self {
            DefaultBackend::Follow(backend) => backend.wait(timeout),
            DefaultBackend::SingleHop(backend) => backend.wait(timeout),
        }
    }
}

/// Public routing backend with race-free completion visibility.
pub struct DefaultNetwork {
    backend: DefaultBackend,
}

impl DefaultNetwork {
    /// Create the backward-compatible routing backend. HTTP(S) requests use the
    /// redirect-following worker implementation.
    pub fn new(loader: Arc<dyn ResourceLoader>) -> Self {
        Self {
            backend: DefaultBackend::Follow(CompletionAware::new(fetch_core::DefaultNetwork::new(
                loader,
            ))),
        }
    }

    /// Create a routing backend whose HTTP(S) requests perform one loader hop.
    ///
    /// Non-network schemes keep the existing LocalNetwork behavior. This makes
    /// the constructor a drop-in transport for session-level redirect
    /// orchestration without moving fast local resources onto worker threads.
    pub fn new_single_hop(loader: Arc<dyn ResourceLoader>) -> Self {
        Self {
            backend: DefaultBackend::SingleHop(CompletionAware::new(SingleHopDefaultCore::new(
                loader,
            ))),
        }
    }
}

impl NetworkBackend for DefaultNetwork {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        self.backend.start(id, request)
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        self.backend.poll()
    }

    fn cancel(&self, id: FetchId) {
        self.backend.cancel(id);
    }

    fn is_busy(&self) -> bool {
        self.backend.is_busy()
    }

    fn wait(&self, timeout: Duration) -> bool {
        self.backend.wait(timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    use super::super::fetch_core::FetchError;

    struct CompletionAfterIdle {
        polls: Cell<u8>,
    }

    impl NetworkBackend for CompletionAfterIdle {
        fn cancel(&self, _id: FetchId) {}
        fn start(&self, _id: FetchId, _request: FetchRequest) -> Result<(), FetchError> {
            Ok(())
        }

        fn poll(&self) -> Vec<FetchCompletion> {
            let poll = self.polls.get();
            self.polls.set(poll + 1);
            if poll == 1 {
                vec![FetchCompletion {
                    id: 7,
                    result: Err(FetchError::Aborted),
                }]
            } else {
                Vec::new()
            }
        }

        fn is_busy(&self) -> bool {
            false
        }
    }

    #[test]
    fn rechecks_for_completion_after_observed_idle() {
        let network = CompletionAware::new(CompletionAfterIdle {
            polls: Cell::new(0),
        });
        network
            .start(
                7,
                FetchRequest::get(crate::net::Url::parse("https://ready.test/").unwrap()),
            )
            .unwrap();

        assert!(
            network.is_busy(),
            "a completion that appears after the first poll must remain visible"
        );
        let ready = network.poll();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].id, 7);
    }

    struct ImmediatelyReady {
        ready: RefCell<Vec<FetchCompletion>>,
    }

    impl NetworkBackend for ImmediatelyReady {
        fn cancel(&self, id: FetchId) {
            self.ready.borrow_mut().retain(|c| c.id != id);
        }
        fn start(&self, _id: FetchId, _request: FetchRequest) -> Result<(), FetchError> {
            Ok(())
        }

        fn poll(&self) -> Vec<FetchCompletion> {
            std::mem::take(&mut *self.ready.borrow_mut())
        }
    }

    #[test]
    fn cancellation_removes_already_buffered_completion() {
        let network = CompletionAware::new(ImmediatelyReady {
            ready: RefCell::new(vec![FetchCompletion {
                id: 9,
                result: Err(FetchError::Aborted),
            }]),
        });
        network
            .start(
                9,
                FetchRequest::get(crate::net::Url::parse("https://ready.test/").unwrap()),
            )
            .unwrap();

        assert!(network.is_busy());
        network.cancel(9);
        assert!(network.poll().is_empty());
    }
}
