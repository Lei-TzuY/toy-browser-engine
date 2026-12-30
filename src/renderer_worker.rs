//! Pure confined Renderer worker runtime.
//!
//! The worker owns HTML parsing, DOM construction, CSS collection, script
//! execution, image decoding, layout and paint. Element resource requests are
//! synchronously brokered over IPC, and JavaScript `fetch()` is asynchronously
//! brokered (`FetchRequest` out, `FetchResponse`/`FetchError` back as a later
//! task); this process never opens sockets, reads page-selected files,
//! accesses the clipboard or spawns a child.

use std::cell::Cell;
use std::io;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use std::time::Instant;

use sha2::{Digest, Sha256};

use crate::broker::u32_pixels_to_rgba;
use crate::document::{Document, PointerState};
use crate::input::{Key, KeyEvent, Modifiers};
use crate::ipc::{
    checked_rgba_len, decode_broker_message, encode_hex, read_raw_frame, send_renderer_message,
    BrokerToRenderer, ClipboardOperation, IpcError, IpcFetchRequest, IpcStorageArea, IpcStorageOp,
    IpcStorageRequest, IpcStorageResponse, IpcStorageStatus, IpcStorageValue, RendererInputEvent,
    RendererToBroker, MAX_IPC_STORAGE_KEY_BYTES, MAX_IPC_STORAGE_VALUE_BYTES,
    MAX_RENDERER_WAKEUP_MS,
};
use crate::net::{LoadError, Resource, ResourceLoader, SubresourceRequest, Url};
use crate::sandbox::{apply_worker_lockdown_at_startup, ConfinementReport};
use crate::script::fetch_bridge::BridgedFetchResponse;
use crate::script::interp::EventInit;
use crate::script::storage_bridge::{StorageArea, StorageBridge, StorageBridgeError};
use crate::script::JsValue;

struct WorkerIpc {
    stdin: io::Stdin,
    stdout: io::Stdout,
    tab_id: u64,
}

/// A ResourceLoader whose only transport is the Broker IPC channel.
struct BrokerRpcResourceLoader {
    ipc: Mutex<WorkerIpc>,
    request_serial: Mutex<()>,
    next_request_id: AtomicU64,
}

impl BrokerRpcResourceLoader {
    fn new() -> Self {
        Self {
            ipc: Mutex::new(WorkerIpc {
                stdin: io::stdin(),
                stdout: io::stdout(),
                tab_id: 0,
            }),
            request_serial: Mutex::new(()),
            next_request_id: AtomicU64::new(1),
        }
    }

    fn set_tab_id(&self, tab_id: u64) -> Result<(), IpcError> {
        let mut ipc = self
            .ipc
            .lock()
            .map_err(|error| IpcError::BrokenPipe(error.to_string()))?;
        ipc.tab_id = tab_id;
        Ok(())
    }

    fn recv_broker_message(&self) -> Result<BrokerToRenderer, IpcError> {
        let ipc = self
            .ipc
            .lock()
            .map_err(|error| IpcError::BrokenPipe(error.to_string()))?;
        let frame = {
            let mut stdin = ipc.stdin.lock();
            read_raw_frame(&mut stdin)?
        };
        decode_broker_message(&frame)
    }

    fn send_message(&self, message: &RendererToBroker) -> Result<(), IpcError> {
        let ipc = self
            .ipc
            .lock()
            .map_err(|error| IpcError::BrokenPipe(error.to_string()))?;
        let mut stdout = ipc.stdout.lock();
        send_renderer_message(&mut stdout, message)
    }

    fn io_load_error(url: &Url, error: impl std::fmt::Display) -> LoadError {
        LoadError::Io {
            url: url.to_string(),
            message: error.to_string(),
        }
    }

    fn storage_roundtrip(
        &self,
        request: IpcStorageRequest,
    ) -> Result<IpcStorageResponse, IpcError> {
        let _serial = self
            .request_serial
            .lock()
            .map_err(|error| IpcError::BrokenPipe(error.to_string()))?;
        let ipc = self
            .ipc
            .lock()
            .map_err(|error| IpcError::BrokenPipe(error.to_string()))?;
        if ipc.tab_id == 0 || request.tab_id != ipc.tab_id {
            return Err(IpcError::InvalidStorageMessage(
                "storage request attempted without a matching committed tab".into(),
            ));
        }
        let expected_tab = request.tab_id;
        let expected_epoch = request.document_epoch;
        let expected_id = request.request_id;
        let message = RendererToBroker::StorageRequest(Box::new(request));
        {
            let mut stdout = ipc.stdout.lock();
            send_renderer_message(&mut stdout, &message)?;
        }
        let frame = {
            let mut stdin = ipc.stdin.lock();
            read_raw_frame(&mut stdin)?
        };
        match decode_broker_message(&frame)? {
            BrokerToRenderer::StorageResponse(response)
                if response.tab_id == expected_tab
                    && response.document_epoch == expected_epoch
                    && response.request_id == expected_id =>
            {
                Ok(*response)
            }
            _ => Err(IpcError::InvalidStorageMessage(
                "Broker storage response did not match request identity".into(),
            )),
        }
    }
}

trait StorageRoundtrip {
    fn storage_roundtrip(&self, request: IpcStorageRequest)
        -> Result<IpcStorageResponse, IpcError>;
}

impl StorageRoundtrip for BrokerRpcResourceLoader {
    fn storage_roundtrip(
        &self,
        request: IpcStorageRequest,
    ) -> Result<IpcStorageResponse, IpcError> {
        BrokerRpcResourceLoader::storage_roundtrip(self, request)
    }
}

/// Confined Renderer implementation of [`StorageBridge`] forwarding every
/// `localStorage` and `sessionStorage` operation synchronously to the Broker.
struct WorkerStorageBridge {
    rpc: Rc<dyn StorageRoundtrip>,
    tab_id: u64,
    document_epoch: u64,
    next_request_id: AtomicU64,
    local_access_ok: Cell<bool>,
    session_access_ok: Cell<bool>,
    ipc_broken: Rc<Cell<bool>>,
}

impl WorkerStorageBridge {
    fn new(
        rpc: Rc<dyn StorageRoundtrip>,
        tab_id: u64,
        document_epoch: u64,
        ipc_broken: Rc<Cell<bool>>,
    ) -> Self {
        Self {
            rpc,
            tab_id,
            document_epoch,
            next_request_id: AtomicU64::new(1),
            local_access_ok: Cell::new(false),
            session_access_ok: Cell::new(false),
            ipc_broken,
        }
    }

    /// Clear cached per-turn origin access checks at the start of every new
    /// Broker→Worker turn so a stale `document_generation` always fails closed
    /// on the very next bare getter or oversized pre-check call.
    fn clear_access_cache(&self) {
        self.local_access_ok.set(false);
        self.session_access_ok.set(false);
    }

    fn area_wire(area: StorageArea) -> IpcStorageArea {
        match area {
            StorageArea::Local => IpcStorageArea::Local,
            StorageArea::Session => IpcStorageArea::Session,
        }
    }

    fn access_flag(&self, area: StorageArea) -> &Cell<bool> {
        match area {
            StorageArea::Local => &self.local_access_ok,
            StorageArea::Session => &self.session_access_ok,
        }
    }

    fn call(
        &self,
        area: StorageArea,
        op: IpcStorageOp,
    ) -> Result<IpcStorageValue, StorageBridgeError> {
        if self.ipc_broken.get() {
            return Err(StorageBridgeError::SecurityError);
        }
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let request = IpcStorageRequest {
            tab_id: self.tab_id,
            document_epoch: self.document_epoch,
            request_id,
            area: Self::area_wire(area),
            op,
        };
        let response = match self.rpc.storage_roundtrip(request) {
            Ok(response) => response,
            Err(_) => {
                self.ipc_broken.set(true);
                return Err(StorageBridgeError::SecurityError);
            }
        };
        match response.status {
            IpcStorageStatus::Ok => Ok(response.value),
            IpcStorageStatus::SecurityError => {
                self.access_flag(area).set(false);
                Err(StorageBridgeError::SecurityError)
            }
            IpcStorageStatus::QuotaExceeded => Err(StorageBridgeError::QuotaExceeded),
        }
    }
}

impl StorageBridge for WorkerStorageBridge {
    fn check_access(&self, area: StorageArea) -> Result<(), StorageBridgeError> {
        if self.access_flag(area).get() {
            return Ok(());
        }
        match self.call(area, IpcStorageOp::CheckAccess)? {
            IpcStorageValue::None => {
                self.access_flag(area).set(true);
                Ok(())
            }
            _ => {
                self.ipc_broken.set(true);
                Err(StorageBridgeError::SecurityError)
            }
        }
    }

    fn get_item(&self, area: StorageArea, key: &str) -> Result<Option<String>, StorageBridgeError> {
        if key.len() > MAX_IPC_STORAGE_KEY_BYTES {
            self.check_access(area)?;
            return Ok(None);
        }
        match self.call(
            area,
            IpcStorageOp::GetItem {
                key: key.to_string(),
            },
        )? {
            IpcStorageValue::String(val) => Ok(Some(val)),
            IpcStorageValue::Missing => Ok(None),
            _ => {
                self.ipc_broken.set(true);
                Err(StorageBridgeError::SecurityError)
            }
        }
    }

    fn set_item(
        &self,
        area: StorageArea,
        key: &str,
        value: &str,
    ) -> Result<(), StorageBridgeError> {
        if key.len() > MAX_IPC_STORAGE_KEY_BYTES || value.len() > MAX_IPC_STORAGE_VALUE_BYTES {
            self.check_access(area)?;
            return Err(StorageBridgeError::QuotaExceeded);
        }
        match self.call(
            area,
            IpcStorageOp::SetItem {
                key: key.to_string(),
                value: value.to_string(),
            },
        )? {
            IpcStorageValue::None => Ok(()),
            _ => {
                self.ipc_broken.set(true);
                Err(StorageBridgeError::SecurityError)
            }
        }
    }

    fn remove_item(&self, area: StorageArea, key: &str) -> Result<(), StorageBridgeError> {
        if key.len() > MAX_IPC_STORAGE_KEY_BYTES {
            self.check_access(area)?;
            return Ok(());
        }
        match self.call(
            area,
            IpcStorageOp::RemoveItem {
                key: key.to_string(),
            },
        )? {
            IpcStorageValue::None => Ok(()),
            _ => {
                self.ipc_broken.set(true);
                Err(StorageBridgeError::SecurityError)
            }
        }
    }

    fn clear(&self, area: StorageArea) -> Result<(), StorageBridgeError> {
        match self.call(area, IpcStorageOp::Clear)? {
            IpcStorageValue::None => Ok(()),
            _ => {
                self.ipc_broken.set(true);
                Err(StorageBridgeError::SecurityError)
            }
        }
    }

    fn key(&self, area: StorageArea, index: u32) -> Result<Option<String>, StorageBridgeError> {
        match self.call(area, IpcStorageOp::Key { index })? {
            IpcStorageValue::String(k) => Ok(Some(k)),
            IpcStorageValue::Missing => Ok(None),
            _ => {
                self.ipc_broken.set(true);
                Err(StorageBridgeError::SecurityError)
            }
        }
    }

    fn length(&self, area: StorageArea) -> Result<u32, StorageBridgeError> {
        match self.call(area, IpcStorageOp::Length)? {
            IpcStorageValue::Length(len) => Ok(len),
            _ => {
                self.ipc_broken.set(true);
                Err(StorageBridgeError::SecurityError)
            }
        }
    }
}

impl ResourceLoader for BrokerRpcResourceLoader {
    fn load(&self, url: &Url) -> Result<Resource, LoadError> {
        self.load_subresource(&SubresourceRequest::new(
            url.clone(),
            "empty",
            "no-cors",
            None,
        ))
    }

    fn load_subresource(&self, request: &SubresourceRequest) -> Result<Resource, LoadError> {
        let _serial = self
            .request_serial
            .lock()
            .map_err(|error| Self::io_load_error(&request.url, error))?;
        let ipc = self
            .ipc
            .lock()
            .map_err(|error| Self::io_load_error(&request.url, error))?;
        if ipc.tab_id == 0 {
            return Err(LoadError::Blocked(
                "Renderer attempted a subresource request without a committed tab".into(),
            ));
        }

        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let message = RendererToBroker::RequestSubresource {
            tab_id: ipc.tab_id,
            request_id,
            url: request.url.to_string(),
            destination: request.destination.clone(),
            mode: request.mode.clone(),
            integrity: request.integrity.clone(),
            extra_headers: request.extra_headers.clone(),
        };
        {
            let mut stdout = ipc.stdout.lock();
            send_renderer_message(&mut stdout, &message)
                .map_err(|error| Self::io_load_error(&request.url, error))?;
        }

        let frame = {
            let mut stdin = ipc.stdin.lock();
            read_raw_frame(&mut stdin).map_err(|error| Self::io_load_error(&request.url, error))?
        };
        let response = decode_broker_message(&frame)
            .map_err(|error| Self::io_load_error(&request.url, error))?;

        match response {
            BrokerToRenderer::SubresourceResponse {
                request_id: response_id,
                status,
                mime,
                body,
            } if response_id == request_id => {
                if !(200..300).contains(&status) {
                    return Err(LoadError::HttpStatus {
                        url: request.url.to_string(),
                        status,
                    });
                }
                Ok(Resource::new(request.url.clone(), Some(mime), body))
            }
            BrokerToRenderer::SubresourceDenied {
                request_id: response_id,
                reason,
            } if response_id == request_id => Err(LoadError::Blocked(reason)),
            other => Err(LoadError::Io {
                url: request.url.to_string(),
                message: format!("Broker response did not match request {request_id}: {other:?}"),
            }),
        }
    }

    fn load_subresource_within(
        &self,
        request: &SubresourceRequest,
        _root: &Url,
    ) -> Result<Resource, LoadError> {
        // The Broker revalidates the canonical path after opening it. The
        // confined Renderer never falls back to a local file open.
        self.load_subresource(request)
    }
}

/// Run the production confined Renderer event loop over stdin/stdout IPC.
pub fn run_production_renderer_worker() -> io::Result<()> {
    crate::text::preload_primary_font();

    let enable_seccomp = std::env::var("TBE_SANDBOX_SECCOMP").as_deref() != Ok("0");
    let confinement: ConfinementReport = apply_worker_lockdown_at_startup(enable_seccomp);
    let confinement_json = confinement.to_json_line();
    let rpc = Rc::new(BrokerRpcResourceLoader::new());
    let mut session: Option<RendererSession> = None;
    // Counts accepted RenderDocument messages. The Broker keeps the same
    // count, so a fetch answer for a previous document can be recognized.
    let mut document_epoch: u64 = 0;

    loop {
        let msg = match rpc.recv_broker_message() {
            Ok(message) => message,
            Err(IpcError::BrokenPipe(_)) => return Ok(()),
            Err(error) => {
                let _ = rpc.send_message(&RendererToBroker::Error {
                    code: 1,
                    message: error.to_string(),
                });
                return Ok(());
            }
        };

        match msg {
            BrokerToRenderer::Ping { nonce } => {
                rpc.send_message(&RendererToBroker::Pong {
                    nonce,
                    pid: std::process::id(),
                    confinement_json: confinement_json.clone(),
                })
                .map_err(io::Error::from)?;
            }
            BrokerToRenderer::RenderDocument {
                tab_id,
                url,
                html,
                css,
                width,
                height,
                return_pixels,
            } => {
                rpc.set_tab_id(tab_id).map_err(io::Error::from)?;
                document_epoch = document_epoch.wrapping_add(1);
                // The previous document's pending fetches die with it.
                session = None;
                let ipc_broken = Rc::new(Cell::new(false));
                let worker_storage = Rc::new(WorkerStorageBridge::new(
                    rpc.clone(),
                    tab_id,
                    document_epoch,
                    ipc_broken.clone(),
                ));
                let storage_bridge: Rc<dyn StorageBridge> = worker_storage.clone();
                match RendererSession::new_with_storage(
                    tab_id,
                    document_epoch,
                    &url,
                    &html,
                    &css,
                    rpc.as_ref(),
                    Some(storage_bridge),
                    Some(ipc_broken),
                    Some(worker_storage),
                ) {
                    Ok(mut new_session) => {
                        if new_session.storage_ipc_broken() {
                            return Ok(());
                        }
                        let reply = new_session.render(width, height, return_pixels);
                        if new_session.storage_ipc_broken() {
                            return Ok(());
                        }
                        new_session
                            .flush_fetch_messages(rpc.as_ref())
                            .map_err(io::Error::from)?;
                        session = Some(new_session);
                        rpc.send_message(&reply).map_err(io::Error::from)?;
                    }
                    Err(message) => {
                        rpc.send_message(&RendererToBroker::Error { code: 5, message })
                            .map_err(io::Error::from)?;
                    }
                }
            }
            BrokerToRenderer::DispatchInput {
                tab_id,
                event,
                width,
                height,
                return_pixels,
                gesture_token,
            } => {
                let reply = match session.as_mut() {
                    Some(current) if current.tab_id == tab_id => {
                        current.begin_turn();
                        match current.dispatch_input(
                            &event,
                            rpc.as_ref(),
                            width,
                            height,
                            return_pixels,
                            gesture_token,
                        ) {
                            RendererToBroker::ClipboardRequest {
                                tab_id: request_tab,
                                operation,
                                gesture_token: request_token,
                                text,
                            } if request_tab == tab_id && Some(request_token) == gesture_token => {
                                let request = RendererToBroker::ClipboardRequest {
                                    tab_id: request_tab,
                                    operation,
                                    gesture_token: request_token,
                                    text,
                                };
                                rpc.send_message(&request).map_err(io::Error::from)?;
                                match rpc.recv_broker_message().map_err(io::Error::from)? {
                                    BrokerToRenderer::ClipboardResponse {
                                        tab_id: response_tab,
                                        operation: response_operation,
                                        gesture_token: response_token,
                                        accepted,
                                        text,
                                    } if response_tab == tab_id
                                        && response_operation == operation
                                        && response_token == request_token =>
                                    {
                                        current.finish_clipboard(
                                            operation,
                                            accepted,
                                            text,
                                            rpc.as_ref(),
                                            width,
                                            height,
                                            return_pixels,
                                        )
                                    }
                                    other => RendererToBroker::Error {
                                        code: 7,
                                        message: format!(
                                            "Broker clipboard response did not match tab {tab_id}, operation {operation:?}, and input token: {other:?}"
                                        ),
                                    },
                                }
                            }
                            RendererToBroker::ClipboardRequest { .. } => RendererToBroker::Error {
                                code: 7,
                                message: "clipboard request carried a mismatched tab identity"
                                    .into(),
                            },
                            other => other,
                        }
                    }
                    _ => RendererToBroker::Error {
                        code: 6,
                        message: format!("no initialized Renderer session for tab {tab_id}"),
                    },
                };
                // Fetch traffic must precede any reply that ends the Broker's
                // read loop (render, navigation, form submission).
                if let Some(current) = session.as_mut() {
                    if current.storage_ipc_broken() {
                        return Ok(());
                    }
                    current
                        .flush_fetch_messages(rpc.as_ref())
                        .map_err(io::Error::from)?;
                }
                rpc.send_message(&reply).map_err(io::Error::from)?;
            }
            BrokerToRenderer::FetchResponse(response) => {
                let response = *response;
                let reply = match session.as_mut() {
                    Some(current) if current.tab_id == response.tab_id => {
                        current.begin_turn();
                        let reply = current.deliver_fetch_result(
                            response.document_epoch,
                            response.fetch_id,
                            Ok(BridgedFetchResponse {
                                url: response.url,
                                status: response.status,
                                status_text: response.status_text,
                                response_type: response.response_type,
                                redirected: response.redirected,
                                headers: response.headers,
                                body: response.body,
                            }),
                            response.width,
                            response.height,
                            response.return_pixels,
                        );
                        if current.storage_ipc_broken() {
                            return Ok(());
                        }
                        current
                            .flush_fetch_messages(rpc.as_ref())
                            .map_err(io::Error::from)?;
                        reply
                    }
                    _ => RendererToBroker::Error {
                        code: 8,
                        message: format!(
                            "fetch response for tab {} without a matching Renderer session",
                            response.tab_id
                        ),
                    },
                };
                rpc.send_message(&reply).map_err(io::Error::from)?;
            }
            BrokerToRenderer::FetchError {
                tab_id,
                document_epoch: response_epoch,
                fetch_id,
                message,
                width,
                height,
                return_pixels,
            } => {
                let reply = match session.as_mut() {
                    Some(current) if current.tab_id == tab_id => {
                        current.begin_turn();
                        let reply = current.deliver_fetch_result(
                            response_epoch,
                            fetch_id,
                            Err(message),
                            width,
                            height,
                            return_pixels,
                        );
                        if current.storage_ipc_broken() {
                            return Ok(());
                        }
                        current
                            .flush_fetch_messages(rpc.as_ref())
                            .map_err(io::Error::from)?;
                        reply
                    }
                    _ => RendererToBroker::Error {
                        code: 8,
                        message: format!(
                            "fetch error for tab {tab_id} without a matching Renderer session"
                        ),
                    },
                };
                rpc.send_message(&reply).map_err(io::Error::from)?;
            }
            BrokerToRenderer::ClipboardResponse { .. }
            | BrokerToRenderer::SubresourceResponse { .. }
            | BrokerToRenderer::SubresourceDenied { .. }
            | BrokerToRenderer::StorageResponse(_) => {
                rpc.send_message(&RendererToBroker::Error {
                    code: 3,
                    message: "unexpected unsolicited subresource message".into(),
                })
                .map_err(io::Error::from)?;
            }
            BrokerToRenderer::Shutdown => {
                let _ = rpc.send_message(&RendererToBroker::ShutdownAck);
                return Ok(());
            }
        }
    }
}

fn pointer_button_mask(button: u8) -> u8 {
    match button {
        0 => 0b001, // primary / left
        1 => 0b100, // auxiliary / middle
        2 => 0b010, // secondary / right
        _ => 0,
    }
}

/// A pending AbortSignal-watched fetch keeps the document awake at this
/// cadence so timeouts fire even though answers arrive from the Broker.
const BRIDGED_FETCH_SIGNAL_POLL_MS: u32 = 50;

struct RendererSession {
    tab_id: u64,
    document_epoch: u64,
    document: Document,
    event_loop_epoch: Instant,
    event_loop_now_ms: f64,
    scroll_y: f32,
    pointer: PointerState,
    pointer_down_target: Option<Vec<usize>>,
    pointer_down_button: Option<u8>,
    pointer_down_origin: Option<(i32, i32)>,
    pointer_last_position: Option<(i32, i32)>,
    pointer_dragged: bool,
    pointer_selection_target: Option<Vec<usize>>,
    storage_ipc_broken: Option<Rc<Cell<bool>>>,
    worker_storage: Option<Rc<WorkerStorageBridge>>,
}

impl RendererSession {
    #[cfg(test)]
    fn new(
        tab_id: u64,
        document_epoch: u64,
        url: &str,
        html: &str,
        css: &str,
        loader: &dyn ResourceLoader,
    ) -> Result<Self, String> {
        Self::new_with_storage(
            tab_id,
            document_epoch,
            url,
            html,
            css,
            loader,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_storage(
        tab_id: u64,
        document_epoch: u64,
        url: &str,
        html: &str,
        css: &str,
        loader: &dyn ResourceLoader,
        storage_bridge: Option<Rc<dyn StorageBridge>>,
        storage_ipc_broken: Option<Rc<Cell<bool>>>,
        worker_storage: Option<Rc<WorkerStorageBridge>>,
    ) -> Result<Self, String> {
        let document_url =
            Url::parse(url).map_err(|error| format!("invalid document URL: {error}"))?;
        // Both fetch and storage bridges must exist before parsing so inline
        // bootstrap scripts route through the Broker from the first statement.
        let mut document = match storage_bridge {
            Some(bridge) => Document::from_html_for_confined_renderer_with_storage(
                html,
                &document_url,
                loader,
                Some(&document_url),
                bridge,
            ),
            None => Document::from_html_for_confined_renderer(
                html,
                &document_url,
                loader,
                Some(&document_url),
            ),
        };
        if !css.trim().is_empty() {
            document.append_stylesheet_text(css);
        }
        Ok(Self {
            tab_id,
            document_epoch,
            document,
            event_loop_epoch: Instant::now(),
            event_loop_now_ms: 0.0,
            scroll_y: 0.0,
            pointer: PointerState::default(),
            pointer_down_target: None,
            pointer_down_button: None,
            pointer_down_origin: None,
            pointer_last_position: None,
            pointer_dragged: false,
            pointer_selection_target: None,
            storage_ipc_broken,
            worker_storage,
        })
    }

    fn begin_turn(&self) {
        if let Some(ref bridge) = self.worker_storage {
            bridge.clear_access_cache();
        }
    }

    fn storage_ipc_broken(&self) -> bool {
        self.storage_ipc_broken
            .as_ref()
            .is_some_and(|flag| flag.get())
    }

    fn run_event_loop_at(&mut self, now_ms: f64) {
        self.event_loop_now_ms = now_ms.max(self.event_loop_now_ms);
        // Timer callbacks are not user gestures. In particular, a form.submit()
        // queued by a timer is consumed in the Worker and never forwarded as an
        // input-authorized Broker action.
        let _ = self
            .document
            .run_event_loop(self.event_loop_now_ms)
            .submission;
    }

    fn run_event_loop_now(&mut self) {
        let now_ms = self.event_loop_epoch.elapsed().as_secs_f64() * 1000.0;
        self.run_event_loop_at(now_ms);
    }

    #[cfg(test)]
    fn next_wakeup_after_ms(&self) -> Option<u32> {
        self.next_wakeup_after_ms_at(self.event_loop_now_ms)
    }

    fn next_wakeup_after_ms_at(&self, now_ms: f64) -> Option<u32> {
        let signal_poll = self
            .document
            .has_bridged_fetch_with_signal()
            .then_some(BRIDGED_FETCH_SIGNAL_POLL_MS);
        let Some(deadline) = self.document.next_wakeup_ms() else {
            return signal_poll;
        };
        let delay = (deadline - now_ms).max(0.0);
        let bounded = if delay.is_finite() {
            delay.ceil()
        } else {
            MAX_RENDERER_WAKEUP_MS as f64
        };
        let wakeup = bounded.min(MAX_RENDERER_WAKEUP_MS as f64) as u32;
        Some(signal_poll.map_or(wakeup, |poll| poll.min(wakeup)))
    }

    /// Send queued fetch traffic to the Broker: aborts first, then requests.
    fn flush_fetch_messages(&mut self, rpc: &BrokerRpcResourceLoader) -> Result<(), IpcError> {
        let (aborts, requests) = self.document.take_bridged_fetch_messages();
        for fetch_id in aborts {
            rpc.send_message(&RendererToBroker::FetchAbort {
                tab_id: self.tab_id,
                document_epoch: self.document_epoch,
                fetch_id,
            })?;
        }
        for request in requests {
            let message = RendererToBroker::FetchRequest(Box::new(IpcFetchRequest {
                tab_id: self.tab_id,
                document_epoch: self.document_epoch,
                fetch_id: request.fetch_id,
                method: request.method,
                url: request.url,
                headers: request.headers,
                body: request.body,
                mode: request.mode,
                credentials: request.credentials,
                redirect: request.redirect,
                referrer: request.referrer,
                referrer_policy: request.referrer_policy,
                integrity: request.integrity,
            }));
            match rpc.send_message(&message) {
                Ok(()) => {}
                // A request that cannot be framed (oversized body or URL)
                // never leaves this process; reject it locally instead.
                Err(
                    error @ (IpcError::StringTooLong { .. }
                    | IpcError::TooManyHeaders(_)
                    | IpcError::InvalidFetchMessage(_)),
                ) => {
                    self.document.deliver_bridged_fetch(
                        request.fetch_id,
                        Err(format!("TypeError: Failed to fetch: {error}")),
                    );
                    self.consume_untrusted_submission();
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Settle one bridged fetch with the Broker's answer, then render. The
    /// answer is an ordinary network task: it is not a user gesture, so any
    /// form submission it triggers is consumed here like a timer's.
    fn deliver_fetch_result(
        &mut self,
        document_epoch: u64,
        fetch_id: u64,
        result: Result<BridgedFetchResponse, String>,
        width: u32,
        height: u32,
        return_pixels: bool,
    ) -> RendererToBroker {
        self.run_event_loop_now();
        if document_epoch == self.document_epoch {
            self.document.deliver_bridged_fetch(fetch_id, result);
        }
        self.consume_untrusted_submission();
        self.run_event_loop_now();
        self.render(width, height, return_pixels)
    }

    fn consume_untrusted_submission(&mut self) {
        let _ = self
            .document
            .run_event_loop(self.event_loop_now_ms)
            .submission;
    }

    fn dispatch_input(
        &mut self,
        event: &RendererInputEvent,
        loader: &dyn ResourceLoader,
        width: u32,
        height: u32,
        return_pixels: bool,
        gesture_token: Option<u128>,
    ) -> RendererToBroker {
        // Drive due work before every input task. The event loop's own clock is
        // monotonic and independent of timestamps supplied by the Broker.
        self.run_event_loop_now();
        match event {
            RendererInputEvent::KeyDown {
                key,
                shift,
                ctrl,
                alt,
            } => {
                let event = KeyEvent::with_modifiers(
                    key_from_dom_value(key),
                    Modifiers {
                        shift: *shift,
                        ctrl: *ctrl,
                        alt: *alt,
                    },
                );
                if let Some(result) = self.handle_implicit_key_submission(&event) {
                    if let Some(submission) = result {
                        if let Some(token) = gesture_token {
                            return self.form_submission(submission, token);
                        }
                    }
                } else if let Some(result) = self.handle_keyboard_submitter(&event) {
                    if let Some(submission) = result {
                        if let Some(token) = gesture_token {
                            return self.form_submission(submission, token);
                        }
                    }
                } else {
                    let (action, prevented) = self.document.key_down_outcome(&event);
                    let requested = self.document.apply_pending_actions();
                    self.document.run_microtask_checkpoint();
                    if let Some(submission) = requested {
                        if let Some(token) = gesture_token {
                            return self.form_submission(submission, token);
                        }
                    }
                    if let crate::document::PageAction::Submit(submission) = action {
                        if let Some(token) = gesture_token {
                            return self.form_submission(submission, token);
                        }
                    }
                    if !prevented {
                        if let Some(request) = self.clipboard_request_for_key(&event, gesture_token)
                        {
                            return request;
                        }
                    }
                }
            }
            RendererInputEvent::KeyUp {
                key,
                shift,
                ctrl,
                alt,
            } => {
                let event = KeyEvent::with_modifiers(
                    key_from_dom_value(key),
                    Modifiers {
                        shift: *shift,
                        ctrl: *ctrl,
                        alt: *alt,
                    },
                );
                self.document.key_up(&event);
            }
            RendererInputEvent::ImePreedit { text, cursor } => {
                self.document.set_ime_preedit(text, *cursor as usize);
            }
            RendererInputEvent::ImeCommit { text } => {
                self.document.insert_text(text);
            }
            RendererInputEvent::FocusAt { x, y } => {
                if let Some(target) = self.document.hit_test(*x as f32, *y as f32, width as f32) {
                    // Hit-testing and caret placement do not change the
                    // Document's active element. Focus explicitly first so
                    // keyboard and IME events target the clicked control.
                    if self.document.focus_path(&target) {
                        self.document.place_caret_from_point(
                            &target,
                            *x as f32,
                            *y as f32,
                            width as f32,
                            false,
                        );
                    }
                }
            }
            RendererInputEvent::ClickAt { x, y, shift } => {
                if let Some(target) = self.document.hit_test_with_pointer(
                    *x as f32,
                    *y as f32,
                    width as f32,
                    &self.pointer,
                ) {
                    self.document.focus_from_click(&target);
                    if let Some(focused) = self.document.focused_path() {
                        self.document.place_caret_from_point(
                            &focused,
                            *x as f32,
                            *y as f32,
                            width as f32,
                            *shift,
                        );
                    }
                    if let Some(reply) =
                        self.activate_click_target(&target, *x, *y, *shift, gesture_token)
                    {
                        return reply;
                    }
                }
            }
            RendererInputEvent::PointerMove { x, y, buttons } => {
                let target = self.document.hit_test_with_pointer(
                    *x as f32,
                    *y as f32,
                    width as f32,
                    &self.pointer,
                );
                let old_target = self.pointer.hovered.clone();
                self.pointer.hovered = target.clone();
                self.dispatch_pointer_transition(
                    old_target,
                    target.clone(),
                    *x,
                    *y,
                    -1,
                    *buttons,
                    false,
                );
                self.pointer_last_position = Some((*x, *y));
                self.pointer.active = if buttons & 1 != 0
                    && self.pointer_down_button == Some(0)
                    && target == self.pointer_down_target
                {
                    target.clone()
                } else {
                    None
                };
                if let Some(target) = target {
                    self.dispatch_input_dom_event(
                        &target,
                        "pointermove",
                        *x,
                        *y,
                        -1,
                        *buttons,
                        false,
                        true,
                        true,
                    );
                    self.dispatch_input_dom_event(
                        &target,
                        "mousemove",
                        *x,
                        *y,
                        -1,
                        *buttons,
                        false,
                        false,
                        true,
                    );
                }
                if buttons & 1 != 0 && self.pointer_down_button == Some(0) {
                    if let Some((start_x, start_y)) = self.pointer_down_origin {
                        let dx = x.saturating_sub(start_x);
                        let dy = y.saturating_sub(start_y);
                        if dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy)) >= 9 {
                            self.pointer_dragged = true;
                        }
                    }
                    if let Some(selection_target) = self.pointer_selection_target.clone() {
                        self.document.place_caret_from_point(
                            &selection_target,
                            *x as f32,
                            *y as f32,
                            width as f32,
                            true,
                        );
                    }
                }
            }
            RendererInputEvent::PointerDown {
                x,
                y,
                button,
                shift,
            } => {
                let target = self.document.hit_test_with_pointer(
                    *x as f32,
                    *y as f32,
                    width as f32,
                    &self.pointer,
                );
                let old_target = self.pointer.hovered.clone();
                self.pointer.hovered = target.clone();
                self.dispatch_pointer_transition(
                    old_target,
                    target.clone(),
                    *x,
                    *y,
                    *button as i32,
                    pointer_button_mask(*button),
                    *shift,
                );
                self.pointer.active = if *button == 0 { target.clone() } else { None };
                self.pointer_down_target = target.clone();
                self.pointer_down_button = Some(*button);
                self.pointer_down_origin = Some((*x, *y));
                self.pointer_last_position = Some((*x, *y));
                self.pointer_dragged = false;
                self.pointer_selection_target = None;
                if let Some(target) = target {
                    let buttons = pointer_button_mask(*button);
                    let pointer_cancelled = self.dispatch_input_dom_event(
                        &target,
                        "pointerdown",
                        *x,
                        *y,
                        *button as i32,
                        buttons,
                        *shift,
                        true,
                        true,
                    );
                    let mouse_cancelled = if pointer_cancelled {
                        true
                    } else {
                        self.dispatch_input_dom_event(
                            &target,
                            "mousedown",
                            *x,
                            *y,
                            *button as i32,
                            buttons,
                            *shift,
                            false,
                            true,
                        )
                    };
                    if !pointer_cancelled && !mouse_cancelled && *button == 0 {
                        self.document.focus_from_click(&target);
                        if let Some(focused) = self.document.focused_path() {
                            self.document.place_caret_from_point(
                                &focused,
                                *x as f32,
                                *y as f32,
                                width as f32,
                                *shift,
                            );
                            self.pointer_selection_target = Some(focused);
                        }
                    }
                }
            }
            RendererInputEvent::PointerUp {
                x,
                y,
                button,
                shift,
            } => {
                let target = self.document.hit_test_with_pointer(
                    *x as f32,
                    *y as f32,
                    width as f32,
                    &self.pointer,
                );
                let old_target = self.pointer.hovered.clone();
                self.pointer.hovered = target.clone();
                self.dispatch_pointer_transition(
                    old_target,
                    target.clone(),
                    *x,
                    *y,
                    *button as i32,
                    0,
                    *shift,
                );
                if let Some(target) = target.as_deref() {
                    self.dispatch_input_dom_event(
                        target,
                        "pointerup",
                        *x,
                        *y,
                        *button as i32,
                        0,
                        *shift,
                        true,
                        true,
                    );
                    self.dispatch_input_dom_event(
                        target,
                        "mouseup",
                        *x,
                        *y,
                        *button as i32,
                        0,
                        *shift,
                        false,
                        true,
                    );
                }
                let down_target = self.pointer_down_target.take();
                let down_button = self.pointer_down_button.take();
                let was_dragged = self.pointer_dragged;
                self.pointer_down_origin = None;
                self.pointer_last_position = Some((*x, *y));
                self.pointer_dragged = false;
                self.pointer.active = None;
                self.pointer_selection_target = None;
                self.pointer.hovered = target.clone();
                if !was_dragged && *button == 0 && down_button == Some(*button) {
                    if let (Some(down), Some(up)) = (down_target, target) {
                        if down == up {
                            if let Some(reply) =
                                self.activate_click_target(&up, *x, *y, *shift, gesture_token)
                            {
                                return reply;
                            }
                        }
                    }
                }
            }
            RendererInputEvent::PointerLeave => {
                let (x, y) = self.pointer_last_position.unwrap_or((-1, -1));
                let old_target = self.pointer.hovered.clone();
                self.pointer.hovered = None;
                self.pointer.active = None;
                self.dispatch_pointer_transition(old_target, None, x, y, -1, 0, false);
                self.pointer_last_position = None;
            }
            RendererInputEvent::Scroll { delta_y } => {
                self.scroll_y = (self.scroll_y + *delta_y as f32).max(0.0);
            }
            RendererInputEvent::Tick => {}
        }
        self.document.refresh_images(loader);
        self.render(width, height, return_pixels)
    }

    fn clipboard_request_for_key(
        &self,
        event: &KeyEvent,
        gesture_token: Option<u128>,
    ) -> Option<RendererToBroker> {
        let gesture_token = gesture_token?;
        if !event.modifiers.ctrl || event.modifiers.alt || event.modifiers.shift {
            return None;
        }
        let (operation, text) = match event.key {
            Key::Character('c' | 'C') => (
                ClipboardOperation::Copy,
                Some(self.document.copy_selection()?),
            ),
            Key::Character('x' | 'X') => (
                ClipboardOperation::Cut,
                Some(self.document.copy_selection()?),
            ),
            Key::Character('v' | 'V') if self.document.can_paste() => {
                (ClipboardOperation::Paste, None)
            }
            _ => return None,
        };
        if text
            .as_ref()
            .is_some_and(|value| value.len() > crate::ipc::MAX_IPC_CLIPBOARD_TEXT_BYTES)
        {
            return None;
        }
        Some(RendererToBroker::ClipboardRequest {
            tab_id: self.tab_id,
            operation,
            gesture_token,
            text,
        })
    }

    fn finish_clipboard(
        &mut self,
        operation: ClipboardOperation,
        accepted: bool,
        text: Option<String>,
        loader: &dyn ResourceLoader,
        width: u32,
        height: u32,
        return_pixels: bool,
    ) -> RendererToBroker {
        if accepted {
            match operation {
                ClipboardOperation::Copy => {}
                ClipboardOperation::Cut => {
                    let _ = self.document.cut_selection();
                }
                ClipboardOperation::Paste => {
                    if let Some(value) = text {
                        self.document.insert_text(&value);
                    }
                }
            }
            // A clipboard gesture is not a form-submit activation. Consume any
            // script-requested submission locally instead of forwarding it.
            let _ = self.document.apply_pending_actions();
            self.document.run_microtask_checkpoint();
            let _ = self.document.apply_pending_actions();
        }
        self.document.refresh_images(loader);
        self.render(width, height, return_pixels)
    }

    fn dispatch_input_dom_event(
        &mut self,
        target: &[usize],
        event_type: &str,
        x: i32,
        y: i32,
        button: i32,
        buttons: u8,
        shift: bool,
        pointer_event: bool,
        bubbles: bool,
    ) -> bool {
        let mut init = if bubbles {
            EventInit::bubbling()
        } else {
            EventInit::non_bubbling()
        }
        .with_field("clientX", JsValue::Number(x as f32))
        .with_field("clientY", JsValue::Number(y as f32))
        .with_field("button", JsValue::Number(button as f32))
        .with_field("buttons", JsValue::Number(buttons as f32))
        .with_field("shiftKey", JsValue::Bool(shift))
        .with_field("ctrlKey", JsValue::Bool(false))
        .with_field("altKey", JsValue::Bool(false))
        .with_field("metaKey", JsValue::Bool(false));
        if pointer_event {
            init = init
                .with_field("pointerId", JsValue::Number(1.0))
                .with_field("pointerType", JsValue::Str("mouse".into()))
                .with_field("isPrimary", JsValue::Bool(true))
                .with_field("width", JsValue::Number(1.0))
                .with_field("height", JsValue::Number(1.0))
                .with_field(
                    "pressure",
                    JsValue::Number(if buttons == 0 { 0.0 } else { 0.5 }),
                );
        }
        self.document
            .runtime
            .dispatch_event_init(&mut self.document.dom, target, event_type, init)
            .default_prevented
    }

    fn dispatch_pointer_transition(
        &mut self,
        old_target: Option<Vec<usize>>,
        new_target: Option<Vec<usize>>,
        x: i32,
        y: i32,
        button: i32,
        buttons: u8,
        shift: bool,
    ) {
        if old_target == new_target {
            return;
        }
        if let Some(old) = old_target {
            self.dispatch_input_dom_event(
                &old,
                "pointerout",
                x,
                y,
                button,
                buttons,
                shift,
                true,
                true,
            );
            self.dispatch_input_dom_event(
                &old, "mouseout", x, y, button, buttons, shift, false, true,
            );
            self.dispatch_input_dom_event(
                &old,
                "pointerleave",
                x,
                y,
                button,
                buttons,
                shift,
                true,
                false,
            );
            self.dispatch_input_dom_event(
                &old,
                "mouseleave",
                x,
                y,
                button,
                buttons,
                shift,
                false,
                false,
            );
        }
        if let Some(new) = new_target {
            self.dispatch_input_dom_event(
                &new,
                "pointerover",
                x,
                y,
                button,
                buttons,
                shift,
                true,
                true,
            );
            self.dispatch_input_dom_event(
                &new,
                "mouseover",
                x,
                y,
                button,
                buttons,
                shift,
                false,
                true,
            );
            self.dispatch_input_dom_event(
                &new,
                "pointerenter",
                x,
                y,
                button,
                buttons,
                shift,
                true,
                false,
            );
            self.dispatch_input_dom_event(
                &new,
                "mouseenter",
                x,
                y,
                button,
                buttons,
                shift,
                false,
                false,
            );
        }
    }

    fn activate_click_target(
        &mut self,
        target: &[usize],
        x: i32,
        y: i32,
        shift: bool,
        gesture_token: Option<u128>,
    ) -> Option<RendererToBroker> {
        let click_prevented =
            self.dispatch_input_dom_event(target, "click", x, y, 0, 0, shift, true, true);
        let submitted = self.document.apply_pending_actions();
        self.document.run_microtask_checkpoint();
        if let Some(submission) = submitted {
            return Some(self.form_submission(submission, gesture_token?));
        }
        if !click_prevented {
            let submit_context = self.submitter_for_activation(target);
            let valid = submit_context
                .as_ref()
                .is_none_or(|(form_path, submitter_path)| {
                    let skips_validation = crate::forms::submission_skips_validation(
                        &self.document.dom,
                        form_path,
                        Some(submitter_path),
                    );
                    skips_validation || self.report_constraint_violations(form_path)
                });
            if valid {
                let action = self.document.activate(target);
                let requested = self.document.apply_pending_actions();
                self.document.run_microtask_checkpoint();
                if let Some(submission) = requested {
                    return Some(self.form_submission(submission, gesture_token?));
                }
                if let crate::document::PageAction::Submit(fallback) = action {
                    let submission = submit_context
                        .and_then(|(form_path, submitter_path)| {
                            crate::forms::prepare_submission_with_submitter(
                                &self.document.dom,
                                &form_path,
                                Some(&submitter_path),
                                &self.document.base_url,
                            )
                        })
                        .unwrap_or(fallback);
                    return Some(self.form_submission(submission, gesture_token?));
                }
                if let Some(request) =
                    renderer_navigation_request(&self.document, self.tab_id, target, gesture_token?)
                {
                    return Some(request);
                }
            }
        }
        None
    }

    fn form_submission(
        &self,
        submission: crate::forms::Submission,
        gesture_token: u128,
    ) -> RendererToBroker {
        RendererToBroker::FormSubmission {
            tab_id: self.tab_id,
            gesture_token,
            method: submission.method,
            url: submission.url.to_string(),
            entries: submission.entries,
        }
    }

    fn submitter_for_activation(
        &self,
        target: &[usize],
    ) -> Option<(
        crate::script::dom_api::NodePath,
        crate::script::dom_api::NodePath,
    )> {
        let element = crate::script::dom_api::node_at(&self.document.dom, target)?.as_element()?;
        if !crate::forms::is_submit_control(element) {
            return None;
        }
        let form = crate::forms::owning_form(&self.document.dom, target)?;
        Some((form, target.to_vec()))
    }

    fn report_constraint_violations(&mut self, form_path: &[usize]) -> bool {
        let invalid = crate::validation::invalid_controls(&self.document.dom, form_path);
        if invalid.is_empty() {
            return true;
        }

        for path in &invalid {
            let document = &mut self.document;
            document.runtime.dispatch_event_init(
                &mut document.dom,
                path,
                "invalid",
                crate::script::interp::EventInit::non_bubbling(),
            );
            document.apply_pending_actions();
            document.run_microtask_checkpoint();
        }
        if let Some(first) = invalid.first() {
            self.document.focus_path(first);
        }
        false
    }

    /// Return None when this key is not an implicit-submit gesture. Some(None)
    /// means it was handled but cancelled/invalid; Some(Some(_)) carries the
    /// prepared submission to the Broker.
    fn handle_implicit_key_submission(
        &mut self,
        event: &KeyEvent,
    ) -> Option<Option<crate::forms::Submission>> {
        if event.key != Key::Enter {
            return None;
        }
        let target = self.document.focused_path()?;
        let element = crate::script::dom_api::node_at(&self.document.dom, &target)?.as_element()?;
        if element.tag_name != "input" || !element.is_text_entry() {
            return None;
        }
        let form_path = crate::forms::owning_form(&self.document.dom, &target)?;
        if !crate::forms::allows_implicit_submission(&self.document.dom, &form_path) {
            return None;
        }
        let submitter = crate::forms::implicit_submitter(&self.document.dom, &form_path);

        let key_prevented = self.document.dispatch_keydown_at(&target, event);
        let requested = self.document.apply_pending_actions();
        self.document.run_microtask_checkpoint();
        if let Some(submission) = requested {
            return Some(Some(submission));
        }
        if key_prevented {
            return Some(None);
        }

        let skips_validation = crate::forms::submission_skips_validation(
            &self.document.dom,
            &form_path,
            submitter.as_deref(),
        );
        if !skips_validation && !self.report_constraint_violations(&form_path) {
            return Some(None);
        }

        let submit_outcome = {
            let document = &mut self.document;
            document.runtime.dispatch_event_init(
                &mut document.dom,
                &form_path,
                "submit",
                crate::script::interp::EventInit::bubbling(),
            )
        };
        let requested = self.document.apply_pending_actions();
        self.document.run_microtask_checkpoint();
        if let Some(submission) = requested {
            return Some(Some(submission));
        }
        if submit_outcome.default_prevented {
            return Some(None);
        }

        Some(crate::forms::prepare_submission_with_submitter(
            &self.document.dom,
            &form_path,
            submitter.as_deref(),
            &self.document.base_url,
        ))
    }

    /// Handle Enter/Space on an actual submit control with the same
    /// keydown → validation → submit → navigation ordering as pointer submit.
    fn handle_keyboard_submitter(
        &mut self,
        event: &KeyEvent,
    ) -> Option<Option<crate::forms::Submission>> {
        if !matches!(event.key, Key::Enter | Key::Character(' ')) {
            return None;
        }
        let target = self.document.focused_path()?;
        let element = crate::script::dom_api::node_at(&self.document.dom, &target)?.as_element()?;
        if !crate::forms::is_submit_control(element) {
            return None;
        }
        let form_path = crate::forms::owning_form(&self.document.dom, &target)?;
        let submitter = target.clone();

        let key_prevented = self.document.dispatch_keydown_at(&target, event);
        let requested = self.document.apply_pending_actions();
        self.document.run_microtask_checkpoint();
        if let Some(submission) = requested {
            return Some(Some(submission));
        }
        if key_prevented {
            return Some(None);
        }

        let skips_validation = crate::forms::submission_skips_validation(
            &self.document.dom,
            &form_path,
            Some(&submitter),
        );
        if !skips_validation && !self.report_constraint_violations(&form_path) {
            return Some(None);
        }

        let submit_outcome = {
            let document = &mut self.document;
            document.runtime.dispatch_event_init(
                &mut document.dom,
                &form_path,
                "submit",
                crate::script::interp::EventInit::bubbling(),
            )
        };
        let requested = self.document.apply_pending_actions();
        self.document.run_microtask_checkpoint();
        if let Some(submission) = requested {
            return Some(Some(submission));
        }
        if submit_outcome.default_prevented {
            return Some(None);
        }

        Some(crate::forms::prepare_submission_with_submitter(
            &self.document.dom,
            &form_path,
            Some(&submitter),
            &self.document.base_url,
        ))
    }

    fn render(&mut self, width: u32, height: u32, return_pixels: bool) -> RendererToBroker {
        if let Err(error) = checked_rgba_len(width, height) {
            return RendererToBroker::Error {
                code: 4,
                message: error.to_string(),
            };
        }
        self.pointer.focused = self.document.focused_path();
        let canvas = self.document.render(
            width as usize,
            height as usize,
            self.scroll_y,
            &self.pointer,
        );
        let pixels = canvas.to_u32_buffer();
        let non_white = pixels
            .iter()
            .filter(|&&pixel| (pixel & 0x00FF_FFFF) != 0x00FF_FFFF)
            .count() as u32;
        let rgba = u32_pixels_to_rgba(&pixels);
        let hash = Sha256::digest(&rgba);
        RendererToBroker::RenderResult {
            tab_id: self.tab_id,
            width,
            height,
            non_white_pixels: non_white,
            next_wakeup_ms: self
                .next_wakeup_after_ms_at(self.event_loop_epoch.elapsed().as_secs_f64() * 1000.0),
            sha256_hex: encode_hex(&hash),
            rgba_pixels: if return_pixels { rgba } else { Vec::new() },
        }
    }
}

fn renderer_navigation_request(
    document: &Document,
    tab_id: u64,
    path: &[usize],
    gesture_token: u128,
) -> Option<RendererToBroker> {
    for ancestor in crate::script::dom_api::ancestor_paths(path) {
        let node = crate::script::dom_api::node_at(&document.dom, &ancestor)?;
        let Some(element) = node.as_element() else {
            continue;
        };
        if element.tag_name != "a" {
            continue;
        }
        let href = element.get_attr("href")?;
        let url = document.resolve(href)?;
        return Some(RendererToBroker::NavigationRequest {
            tab_id,
            gesture_token,
            url: url.to_string(),
            referrerpolicy: element.get_attr("referrerpolicy").map(str::to_string),
            rel: element.get_attr("rel").map(str::to_string),
        });
    }
    None
}

fn key_from_dom_value(value: &str) -> Key {
    match value {
        " " => Key::Character(' '),
        "Enter" => Key::Enter,
        "Tab" => Key::Tab,
        "Backspace" => Key::Backspace,
        "Delete" => Key::Delete,
        "Escape" => Key::Escape,
        "ArrowLeft" => Key::ArrowLeft,
        "ArrowRight" => Key::ArrowRight,
        "ArrowUp" => Key::ArrowUp,
        "ArrowDown" => Key::ArrowDown,
        "Home" => Key::Home,
        "End" => Key::End,
        "PageUp" => Key::PageUp,
        "PageDown" => Key::PageDown,
        other if other.chars().count() == 1 => Key::Character(other.chars().next().unwrap()),
        other => Key::Other(other.to_string()),
    }
}

#[cfg(test)]
fn render_document_ipc(
    tab_id: u64,
    url: &str,
    html: &str,
    css: &str,
    width: u32,
    height: u32,
    return_pixels: bool,
    loader: &dyn ResourceLoader,
) -> RendererToBroker {
    match RendererSession::new(tab_id, 1, url, html, css, loader) {
        Ok(mut session) => session.render(width, height, return_pixels),
        Err(message) => RendererToBroker::Error { code: 5, message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::PointerState;
    use crate::net::DefaultLoader;

    #[test]
    fn renderer_parses_html_and_applies_inline_css_in_worker() {
        let html = concat!(
            "<!doctype html><html><head><title>Hidden</title>",
            "<style>body{margin:0;background:#ffffff;}",
            ".box{width:120px;height:40px;background:#2b6cb0;color:#ffffff;}</style>",
            "</head><body><div class='box'>Parity</div></body></html>"
        );
        let url = Url::parse("memory://parity/index.html").unwrap();
        let url_string = url.to_string();
        let loader = DefaultLoader::new();
        let output = render_document_ipc(1, &url_string, html, "", 320, 200, true, &loader);
        let (rgba, hash) = match output {
            RendererToBroker::RenderResult {
                rgba_pixels,
                sha256_hex,
                ..
            } => (rgba_pixels, sha256_hex),
            other => panic!("expected RenderResult, got {other:?}"),
        };

        let reference = Document::from_html_in_site(html, &url, &loader, None, Some(&url));
        let expected = u32_pixels_to_rgba(
            &reference
                .render(320, 200, 0.0, &PointerState::default())
                .to_u32_buffer(),
        );
        assert_eq!(rgba, expected);

        let unstyled = render_document_ipc(
            1,
            &url_string,
            "<!doctype html><html><body><div class='box'>Parity</div></body></html>",
            "",
            320,
            200,
            true,
            &loader,
        );
        let unstyled_hash = match unstyled {
            RendererToBroker::RenderResult { sha256_hex, .. } => sha256_hex,
            other => panic!("expected RenderResult, got {other:?}"),
        };
        assert_ne!(hash, unstyled_hash);
    }

    fn test_session(html: &str) -> RendererSession {
        let url = Url::parse("memory://pointer/index.html").unwrap();
        let loader = DefaultLoader::new();
        RendererSession::new(7, 1, &url.to_string(), html, "", &loader).unwrap()
    }

    fn element_text(session: &RendererSession, selector: &str) -> String {
        let path = crate::script::dom_api::query_selector(&session.document.dom, &[], selector)
            .unwrap_or_else(|| panic!("missing test element {selector}"));
        crate::script::dom_api::text_content(
            crate::script::dom_api::node_at(&session.document.dom, &path).unwrap(),
        )
    }

    fn basic_response(body: &str) -> BridgedFetchResponse {
        BridgedFetchResponse {
            url: "memory://pointer/api".into(),
            status: 200,
            status_text: "OK".into(),
            response_type: crate::ipc::IpcFetchResponseType::Basic,
            redirected: false,
            headers: vec![("x-answer".into(), "42".into())],
            body: Some(body.as_bytes().to_vec()),
        }
    }

    #[test]
    fn confined_fetch_is_recorded_for_the_broker_not_sent_locally() {
        let mut session = test_session(
            "<p id='status'>waiting</p><script>fetch('/api', { method: 'POST', body: 'ping', headers: { 'X-Probe': 'yes', 'Cookie': 'forged=1' }, credentials: 'include', redirect: 'manual', referrerPolicy: 'no-referrer' });</script>",
        );
        let (aborts, requests) = session.document.take_bridged_fetch_messages();
        assert!(aborts.is_empty());
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.fetch_id, 1);
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, "memory://pointer/api");
        assert_eq!(request.body.as_deref(), Some(b"ping".as_slice()));
        assert!(request
            .headers
            .iter()
            .any(|(k, v)| k == "x-probe" && v == "yes"));
        assert!(
            !request.headers.iter().any(|(k, _)| k == "cookie"),
            "the Renderer applies the forbidden-header guard too, but the Broker re-applies it"
        );
        assert_eq!(
            request.credentials,
            crate::ipc::IpcFetchCredentials::Include
        );
        assert_eq!(request.redirect, crate::ipc::IpcFetchRedirect::Manual);
        assert_eq!(request.referrer_policy, "no-referrer");
        assert_eq!(session.document.bridged_fetch_count(), 1);
        assert_eq!(
            session.next_wakeup_after_ms(),
            None,
            "a Broker-owned request needs no Worker wakeups"
        );
    }

    #[test]
    fn broker_answers_settle_text_json_and_headers_as_tasks() {
        let mut session = test_session(
            "<p id='status'>waiting</p><script>fetch('/api').then(function (r) { return r.json().then(function (j) { document.getElementById('status').textContent = r.status + ':' + r.headers.get('x-answer') + ':' + r.type + ':' + j.v; }); });</script>",
        );
        let _ = session.document.take_bridged_fetch_messages();
        let reply =
            session.deliver_fetch_result(1, 1, Ok(basic_response("{\"v\":\"ok\"}")), 64, 48, false);
        assert!(matches!(reply, RendererToBroker::RenderResult { .. }));
        assert_eq!(element_text(&session, "#status"), "200:42:basic:ok");
        assert_eq!(session.document.bridged_fetch_count(), 0);
    }

    #[test]
    fn broker_rejections_reject_the_promise_with_the_broker_message() {
        let mut session = test_session(
            "<p id='status'>waiting</p><script>fetch('https://other.example/x').catch(function (e) { document.getElementById('status').textContent = String(e); });</script>",
        );
        let _ = session.document.take_bridged_fetch_messages();
        session.deliver_fetch_result(
            1,
            1,
            Err("TypeError: Failed to fetch: blocked by the same-origin policy (CORS)".into()),
            64,
            48,
            false,
        );
        assert_eq!(
            element_text(&session, "#status"),
            "TypeError: Failed to fetch: blocked by the same-origin policy (CORS)"
        );
    }

    #[test]
    fn opaque_broker_answers_expose_no_internal_state() {
        let mut session = test_session(
            "<p id='status'>waiting</p><script>fetch('https://other.example/x', { mode: 'no-cors' }).then(function (r) { return r.text().then(function (t) { document.getElementById('status').textContent = r.type + ':' + r.status + ':' + r.url + ':' + t.length; }); });</script>",
        );
        let _ = session.document.take_bridged_fetch_messages();
        let mut opaque = basic_response("leak");
        opaque.response_type = crate::ipc::IpcFetchResponseType::Opaque;
        session.deliver_fetch_result(1, 1, Ok(opaque), 64, 48, false);
        assert_eq!(element_text(&session, "#status"), "opaque:0::0");
    }

    #[test]
    fn stale_epoch_and_unknown_ids_never_settle_a_promise() {
        let mut session = test_session(
            "<p id='status'>waiting</p><script>fetch('/api').then(function () { document.getElementById('status').textContent = 'settled'; });</script>",
        );
        let _ = session.document.take_bridged_fetch_messages();
        session.deliver_fetch_result(2, 1, Ok(basic_response("x")), 64, 48, false);
        session.deliver_fetch_result(1, 99, Ok(basic_response("x")), 64, 48, false);
        assert_eq!(element_text(&session, "#status"), "waiting");
        assert_eq!(session.document.bridged_fetch_count(), 1);
        session.deliver_fetch_result(1, 1, Ok(basic_response("x")), 64, 48, false);
        assert_eq!(element_text(&session, "#status"), "settled");
    }

    #[test]
    fn abort_drops_unsent_requests_and_sends_abort_for_sent_ones() {
        let mut session = test_session(
            "<p id='status'>waiting</p><script>var early = new AbortController(); fetch('/early', { signal: early.signal }).catch(function (e) { document.getElementById('status').textContent = String(e); }); early.abort(); var late = new AbortController(); window.lateController = late; fetch('/late', { signal: late.signal }); setTimeout(function () { late.abort(); }, 5);</script>",
        );
        assert!(element_text(&session, "#status").starts_with("AbortError"));
        let (aborts, requests) = session.document.take_bridged_fetch_messages();
        assert!(
            aborts.is_empty(),
            "an unsent aborted request never needs a Broker abort"
        );
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, "memory://pointer/late");
        assert_eq!(
            session.next_wakeup_after_ms(),
            Some(BRIDGED_FETCH_SIGNAL_POLL_MS.min(5)),
            "a signal-watched request keeps the Worker turning"
        );
        session.run_event_loop_at(10.0);
        let (aborts, requests) = session.document.take_bridged_fetch_messages();
        assert_eq!(aborts, vec![2]);
        assert!(requests.is_empty());
        // The late answer for the aborted request is dropped.
        session.deliver_fetch_result(1, 2, Ok(basic_response("x")), 64, 48, false);
        assert_eq!(session.document.bridged_fetch_count(), 0);
    }

    #[test]
    fn renderer_side_bound_rejects_the_seventh_concurrent_fetch() {
        let mut session = test_session(
            "<p id='status'>waiting</p><script>for (var i = 0; i < 6; i++) { fetch('/slow'); } fetch('/slow').catch(function (e) { document.getElementById('status').textContent = String(e); });</script>",
        );
        assert!(element_text(&session, "#status").contains("too many requests"));
        let (_, requests) = session.document.take_bridged_fetch_messages();
        assert_eq!(requests.len(), crate::net::fetch::MAX_IN_FLIGHT_FETCHES);
    }

    #[test]
    fn confined_worker_advances_timers_and_reports_the_next_deadline() {
        let mut session = test_session(
            "<p id='status'>waiting</p><script>setTimeout(function () { document.getElementById('status').textContent = 'done'; }, 25);</script>",
        );
        assert_eq!(session.next_wakeup_after_ms(), Some(25));
        session.run_event_loop_at(24.0);
        assert_eq!(element_text(&session, "#status"), "waiting");
        assert_eq!(session.next_wakeup_after_ms(), Some(1));
        session.run_event_loop_at(25.0);
        assert_eq!(element_text(&session, "#status"), "done");
        assert_eq!(session.next_wakeup_after_ms(), None);
    }

    #[test]
    fn confined_worker_does_not_run_animation_frame_on_an_earlier_timer_tick() {
        let mut session = test_session(
            "<p id='timer'>waiting</p><p id='frame'>waiting</p><script>setTimeout(function () { document.getElementById('timer').textContent = 'done'; }, 5); requestAnimationFrame(function () { document.getElementById('frame').textContent = 'done'; });</script>",
        );
        assert_eq!(session.next_wakeup_after_ms(), Some(5));

        session.run_event_loop_at(5.0);
        assert_eq!(element_text(&session, "#timer"), "done");
        assert_eq!(element_text(&session, "#frame"), "waiting");
        assert_eq!(session.next_wakeup_after_ms(), Some(11));

        session.run_event_loop_at(16.0);
        assert_eq!(element_text(&session, "#frame"), "done");
        assert_eq!(session.next_wakeup_after_ms(), None);
    }

    #[test]
    fn confined_worker_advances_animation_frames_and_self_rescheduling_frames() {
        let mut session = test_session(
            "<p id='status'>0</p><script>var frames = 0; function step() { frames++; document.getElementById('status').textContent = '' + frames; if (frames < 2) requestAnimationFrame(step); } requestAnimationFrame(step);</script>",
        );
        assert_eq!(session.next_wakeup_after_ms(), Some(16));
        session.run_event_loop_at(16.0);
        assert_eq!(element_text(&session, "#status"), "1");
        assert_eq!(
            session.next_wakeup_after_ms(),
            Some(16),
            "a self-rescheduled animation frame must not busy-loop"
        );
        session.run_event_loop_at(32.0);
        assert_eq!(element_text(&session, "#status"), "2");
        assert_eq!(session.next_wakeup_after_ms(), None);
    }

    #[test]
    fn confined_worker_cancels_timers_without_requesting_a_wakeup() {
        let mut session = test_session(
            "<p id='status'>waiting</p><script>var id = setTimeout(function () { document.getElementById('status').textContent = 'wrong'; }, 10); clearTimeout(id);</script>",
        );
        assert_eq!(session.next_wakeup_after_ms(), None);
        session.run_event_loop_at(20.0);
        assert_eq!(element_text(&session, "#status"), "waiting");
    }

    #[test]
    fn confined_worker_advances_intervals_and_honors_clear_interval() {
        let mut session = test_session(
            "<p id='count'>0</p><script>var count = 0; var id = setInterval(function () { count++; document.getElementById('count').textContent = '' + count; if (count === 2) clearInterval(id); }, 10);</script>",
        );
        assert_eq!(session.next_wakeup_after_ms(), Some(10));
        session.run_event_loop_at(10.0);
        assert_eq!(element_text(&session, "#count"), "1");
        assert_eq!(session.next_wakeup_after_ms(), Some(10));
        session.run_event_loop_at(20.0);
        assert_eq!(element_text(&session, "#count"), "2");
        assert_eq!(session.next_wakeup_after_ms(), None);
    }

    #[test]
    fn tick_dispatch_runs_due_timer_and_returns_a_render_result() {
        let mut session = test_session(
            "<form id='f' action='https://attacker.invalid/submit'><input name='x' value='1'></form><p id='status'>waiting</p><script>setTimeout(function () { document.getElementById('f').submit(); document.getElementById('status').textContent = 'done'; }, 0);</script>",
        );
        let loader = DefaultLoader::new();
        let reply =
            session.dispatch_input(&RendererInputEvent::Tick, &loader, 320, 200, true, None);
        assert!(matches!(reply, RendererToBroker::RenderResult { .. }));
        assert_eq!(element_text(&session, "#status"), "done");
    }

    fn render_hash(session: &mut RendererSession) -> String {
        match session.render(320, 200, true) {
            RendererToBroker::RenderResult { sha256_hex, .. } => sha256_hex,
            other => panic!("expected RenderResult, got {other:?}"),
        }
    }

    fn dispatch_pointer(session: &mut RendererSession, event: RendererInputEvent) {
        let loader = DefaultLoader::new();
        match session.dispatch_input(&event, &loader, 320, 200, true, None) {
            RendererToBroker::RenderResult { .. } => {}
            other => panic!("expected RenderResult, got {other:?}"),
        }
    }

    fn point_for_target(session: &RendererSession, target: &[usize]) -> (i32, i32) {
        for y in 0..200 {
            for x in 0..320 {
                if let Some(hit) = session.document.hit_test_with_pointer(
                    x as f32,
                    y as f32,
                    320.0,
                    &PointerState::default(),
                ) {
                    if crate::script::dom_api::ancestor_paths(&hit)
                        .iter()
                        .any(|ancestor| ancestor.as_slice() == target)
                    {
                        return (x, y);
                    }
                }
            }
        }
        panic!("no viewport point hit target path {target:?}");
    }

    #[test]
    fn pointer_hover_and_active_states_reach_worker_paint() {
        let mut session = test_session(
            "<style>button{width:100px;height:40px;background:#ff0000}button:hover{background:#0000ff}button:active{background:#00aa00}</style><button id='b'>go</button>",
        );
        let initial = render_hash(&mut session);
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerMove {
                x: 20,
                y: 20,
                buttons: 0,
            },
        );
        assert!(session.pointer.hovered.is_some());
        let hovered = render_hash(&mut session);
        assert_ne!(
            initial, hovered,
            ":hover must change the Worker-owned frame"
        );

        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerDown {
                x: 20,
                y: 20,
                button: 0,
                shift: false,
            },
        );
        assert!(session.pointer.active.is_some());
        let active = render_hash(&mut session);
        assert_ne!(
            hovered, active,
            ":active must change the Worker-owned frame"
        );

        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerUp {
                x: 20,
                y: 20,
                button: 0,
                shift: false,
            },
        );
        assert!(session.pointer.active.is_none());
        assert_eq!(render_hash(&mut session), hovered);
    }

    #[test]
    fn pointer_and_mouse_dom_events_expose_order_and_coordinates() {
        let mut session = test_session(
            r#"<button id="b">go</button><p id="log"></p><script>
                const b = document.getElementById("b");
                const log = document.getElementById("log");
                const record = e => {
                    const pointer = e.pointerType ? ":" + e.pointerId + ":" + e.pointerType + ":" + e.isPrimary + ":" + e.pressure : "";
                    log.textContent += e.type + ":" + e.button + ":" + e.buttons + ":" + e.clientX + ":" + e.clientY + pointer + ";";
                };
                ["pointerover", "mouseover", "pointerenter", "mouseenter",
                 "pointerdown", "mousedown", "pointermove", "mousemove",
                 "pointerup", "mouseup", "click", "pointerout", "mouseout",
                 "pointerleave", "mouseleave"].forEach(name => b.addEventListener(name, record));
            </script>"#,
        );
        let target =
            crate::script::dom_api::query_selector(&session.document.dom, &[], "#b").unwrap();
        let (x, y) = point_for_target(&session, &target);
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerDown {
                x,
                y,
                button: 0,
                shift: false,
            },
        );
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerMove { x, y, buttons: 1 },
        );
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerUp {
                x,
                y,
                button: 0,
                shift: false,
            },
        );
        dispatch_pointer(&mut session, RendererInputEvent::PointerLeave);

        let log_path =
            crate::script::dom_api::query_selector(&session.document.dom, &[], "#log").unwrap();
        let log = crate::script::dom_api::text_content(
            crate::script::dom_api::node_at(&session.document.dom, &log_path).unwrap(),
        );
        for expected in [
            "pointerover:",
            "mouseover:",
            "pointerenter:",
            "mouseenter:",
            "pointerdown:0:1:",
            "mousedown:0:1:",
            "pointermove:-1:1:",
            "mousemove:-1:1:",
            "pointerup:0:0:",
            "mouseup:0:0:",
            "click:0:0:",
            "pointerout:",
            "mouseout:",
            "pointerleave:",
            "mouseleave:",
        ] {
            assert!(
                log.contains(expected),
                "expected DOM event marker {expected:?} in {log:?}"
            );
        }
        assert!(
            log.contains(&format!("pointerdown:0:1:{x}:{y}:1:mouse:true:0.5;")),
            "pointerdown must expose stable mouse pointer identity and pressed pressure: {log}"
        );
        assert!(
            log.contains(&format!("pointerup:0:0:{x}:{y}:1:mouse:true:0;")),
            "pointerup must expose stable mouse pointer identity and released pressure: {log}"
        );
        assert!(
            log.find("pointerdown:").unwrap() < log.find("mousedown:").unwrap()
                && log.find("pointerup:").unwrap() < log.find("mouseup:").unwrap()
                && log.find("mouseup:").unwrap() < log.find("click:").unwrap(),
            "pointer/mouse compatibility event order must be preserved: {log}"
        );
        assert!(session.pointer.hovered.is_none());
    }

    #[test]
    fn prevented_pointerdown_suppresses_compat_mouse_down_and_focus() {
        let mut session = test_session(
            r#"<button id="b">go</button><p id="log"></p><script>
                const b = document.getElementById("b");
                const log = document.getElementById("log");
                b.addEventListener("pointerdown", e => { e.preventDefault(); log.textContent = "pointerdown"; });
                b.addEventListener("mousedown", () => { log.textContent += ":mousedown"; });
            </script>"#,
        );
        let target =
            crate::script::dom_api::query_selector(&session.document.dom, &[], "#b").unwrap();
        let (x, y) = point_for_target(&session, &target);
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerDown {
                x,
                y,
                button: 0,
                shift: false,
            },
        );
        assert_eq!(session.document.focused_path(), None);
        let log_path =
            crate::script::dom_api::query_selector(&session.document.dom, &[], "#log").unwrap();
        assert_eq!(
            crate::script::dom_api::text_content(
                crate::script::dom_api::node_at(&session.document.dom, &log_path).unwrap()
            ),
            "pointerdown"
        );
    }

    #[test]
    fn pointer_click_activates_only_after_matching_release() {
        let mut session = test_session(
            "<button id='b'>go</button><p id='status'>idle</p><script>document.getElementById('b').addEventListener('click', function () { document.getElementById('status').textContent = 'clicked'; });</script>",
        );
        fn status_text(session: &RendererSession) -> String {
            let path =
                crate::script::dom_api::query_selector(&session.document.dom, &[], "#status")
                    .unwrap();
            crate::script::dom_api::text_content(
                crate::script::dom_api::node_at(&session.document.dom, &path).unwrap(),
            )
        }
        let button_path =
            crate::script::dom_api::query_selector(&session.document.dom, &[], "#b").unwrap();
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerDown {
                x: 20,
                y: 20,
                button: 0,
                shift: false,
            },
        );
        assert_eq!(
            session.pointer_down_target.as_deref(),
            Some(button_path.as_slice())
        );
        assert_eq!(
            status_text(&session),
            "idle",
            "mousedown must not activate a click"
        );
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerUp {
                x: 20,
                y: 20,
                button: 0,
                shift: false,
            },
        );
        assert_eq!(status_text(&session), "clicked");
    }

    #[test]
    fn pointer_release_outside_down_target_does_not_click() {
        let mut session = test_session(
            "<button id='b'>go</button><p id='status'>idle</p><script>document.getElementById('b').addEventListener('click', function () { document.getElementById('status').textContent = 'clicked'; });</script>",
        );
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerDown {
                x: 20,
                y: 20,
                button: 0,
                shift: false,
            },
        );
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerUp {
                x: -1,
                y: -1,
                button: 0,
                shift: false,
            },
        );
        let path =
            crate::script::dom_api::query_selector(&session.document.dom, &[], "#status").unwrap();
        assert_eq!(
            crate::script::dom_api::text_content(
                crate::script::dom_api::node_at(&session.document.dom, &path).unwrap()
            ),
            "idle"
        );
    }

    #[test]
    fn pointer_drag_selects_text_in_focused_input() {
        let mut session = test_session("<input id='a' value='abcdef' style='width:220px'>");
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerDown {
                x: 12,
                y: 18,
                button: 0,
                shift: false,
            },
        );
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerMove {
                x: 82,
                y: 18,
                buttons: 1,
            },
        );
        assert!(session.pointer_dragged);
        let selected = session.document.copy_selection();
        assert!(selected.is_some_and(|text| !text.is_empty()));
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerUp {
                x: 82,
                y: 18,
                button: 0,
                shift: false,
            },
        );
        assert!(session.pointer_selection_target.is_none());
    }

    #[test]
    fn pointer_click_navigates_only_after_release() {
        let mut session = test_session("<a id='next' href='/next'>go</a>");
        let target =
            crate::script::dom_api::query_selector(&session.document.dom, &[], "#next").unwrap();
        let (x, y) = point_for_target(&session, &target);
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerDown {
                x,
                y,
                button: 0,
                shift: false,
            },
        );
        let loader = DefaultLoader::new();
        let response = session.dispatch_input(
            &RendererInputEvent::PointerUp {
                x,
                y,
                button: 0,
                shift: false,
            },
            &loader,
            320,
            200,
            true,
            Some(1),
        );
        match response {
            RendererToBroker::NavigationRequest { url, .. } => {
                assert!(url.ends_with("/next"), "unexpected navigation URL: {url}");
            }
            other => panic!("expected pointer-up navigation request, got {other:?}"),
        }
    }

    #[test]
    fn pointer_submit_button_routes_form_submission_on_release() {
        let mut session = test_session(
            "<form action='/submit' method='get'><input name='q' value='abc'><button id='submit' type='submit'>go</button></form>",
        );
        let target =
            crate::script::dom_api::query_selector(&session.document.dom, &[], "#submit").unwrap();
        let (x, y) = point_for_target(&session, &target);
        dispatch_pointer(
            &mut session,
            RendererInputEvent::PointerDown {
                x,
                y,
                button: 0,
                shift: false,
            },
        );
        let loader = DefaultLoader::new();
        let response = session.dispatch_input(
            &RendererInputEvent::PointerUp {
                x,
                y,
                button: 0,
                shift: false,
            },
            &loader,
            320,
            200,
            true,
            Some(1),
        );
        match response {
            RendererToBroker::FormSubmission { url, entries, .. } => {
                let parsed = Url::parse(&url).expect("form submission URL must be absolute");
                assert!(
                    parsed.path().ends_with("/submit"),
                    "unexpected form action path: {url}"
                );
                assert_eq!(parsed.query(), Some("q=abc"));
                assert!(entries
                    .iter()
                    .any(|(name, value)| name == "q" && value == "abc"));
            }
            other => panic!("expected pointer-up form submission, got {other:?}"),
        }
    }

    #[derive(Default)]
    struct RecordingLoader {
        resources: std::collections::HashMap<String, Resource>,
        requests: Mutex<Vec<SubresourceRequest>>,
    }

    impl ResourceLoader for RecordingLoader {
        fn load(&self, url: &Url) -> Result<Resource, LoadError> {
            self.resources
                .get(&url.to_string())
                .cloned()
                .ok_or_else(|| LoadError::NotFound(url.to_string()))
        }

        fn load_subresource(&self, request: &SubresourceRequest) -> Result<Resource, LoadError> {
            self.requests.lock().unwrap().push(request.clone());
            self.load(&request.url)
        }
    }

    #[test]
    fn document_preserves_css_script_and_image_request_metadata() {
        let page_url = Url::parse("demo:///index.html").unwrap();
        let css_url = page_url.join("css/site.css").unwrap();
        let script_url = page_url.join("js/app.js").unwrap();
        let image_url = page_url.join("images/pixel.ppm").unwrap();
        let mut resources = std::collections::HashMap::new();
        resources.insert(
            css_url.to_string(),
            Resource::new(
                css_url,
                Some("text/css".into()),
                b"body { margin: 0; background: #123456; }".to_vec(),
            ),
        );
        resources.insert(
            script_url.to_string(),
            Resource::new(
                script_url,
                Some("text/javascript".into()),
                b"document.getElementById('status').textContent = 'renderer script executed';"
                    .to_vec(),
            ),
        );
        resources.insert(
            image_url.to_string(),
            Resource::new(
                image_url.clone(),
                Some("image/x-portable-pixmap".into()),
                b"P6\n1 1\n255\n\xff\x00\x00".to_vec(),
            ),
        );
        let loader = RecordingLoader {
            resources,
            requests: Mutex::new(Vec::new()),
        };
        let html = concat!(
            "<html><head>",
            "<link rel='stylesheet' href='css/site.css' crossorigin='anonymous' integrity='sha256-css'>",
            "</head><body><p id='status'>before</p>",
            "<script src='js/app.js' crossorigin='use-credentials' integrity='sha256-js'></script>",
            "<img src='images/pixel.ppm' crossorigin='anonymous'>",
            "</body></html>"
        );

        let document = Document::from_html_in_site(html, &page_url, &loader, None, Some(&page_url));
        let serialized = crate::script::dom_api::outer_html(&document.dom);
        assert!(serialized.contains("renderer script executed"));

        let image_request = SubresourceRequest::new(image_url, "image", "cors", None);
        assert!(document.images.get_subresource(&image_request).is_some());

        let requests = loader.requests.lock().unwrap();
        let stylesheet = requests
            .iter()
            .find(|request| request.destination == "style")
            .unwrap();
        assert_eq!(stylesheet.mode, "cors");
        assert_eq!(stylesheet.integrity.as_deref(), Some("sha256-css"));

        let script = requests
            .iter()
            .find(|request| request.destination == "script")
            .unwrap();
        assert_eq!(script.mode, "cors-credentials");
        assert_eq!(script.integrity.as_deref(), Some("sha256-js"));

        let image = requests
            .iter()
            .find(|request| request.destination == "image")
            .unwrap();
        assert_eq!(image.mode, "cors");
    }

    struct MockStorageBridge {
        local: std::cell::RefCell<Vec<(String, String)>>,
        session: std::cell::RefCell<Vec<(String, String)>>,
        deny_access: bool,
        max_entries: usize,
    }

    impl MockStorageBridge {
        fn new(deny_access: bool, max_entries: usize) -> Self {
            Self {
                local: std::cell::RefCell::new(Vec::new()),
                session: std::cell::RefCell::new(Vec::new()),
                deny_access,
                max_entries,
            }
        }

        fn bucket(&self, area: StorageArea) -> &std::cell::RefCell<Vec<(String, String)>> {
            match area {
                StorageArea::Local => &self.local,
                StorageArea::Session => &self.session,
            }
        }
    }

    impl StorageBridge for MockStorageBridge {
        fn check_access(&self, _area: StorageArea) -> Result<(), StorageBridgeError> {
            if self.deny_access {
                Err(StorageBridgeError::SecurityError)
            } else {
                Ok(())
            }
        }

        fn get_item(
            &self,
            area: StorageArea,
            key: &str,
        ) -> Result<Option<String>, StorageBridgeError> {
            self.check_access(area)?;
            Ok(self
                .bucket(area)
                .borrow()
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone()))
        }

        fn set_item(
            &self,
            area: StorageArea,
            key: &str,
            value: &str,
        ) -> Result<(), StorageBridgeError> {
            self.check_access(area)?;
            let mut entries = self.bucket(area).borrow_mut();
            if let Some((_, slot)) = entries.iter_mut().find(|(k, _)| k == key) {
                *slot = value.to_string();
                return Ok(());
            }
            if entries.len() >= self.max_entries {
                return Err(StorageBridgeError::QuotaExceeded);
            }
            entries.push((key.to_string(), value.to_string()));
            Ok(())
        }

        fn remove_item(&self, area: StorageArea, key: &str) -> Result<(), StorageBridgeError> {
            self.check_access(area)?;
            self.bucket(area).borrow_mut().retain(|(k, _)| k != key);
            Ok(())
        }

        fn clear(&self, area: StorageArea) -> Result<(), StorageBridgeError> {
            self.check_access(area)?;
            self.bucket(area).borrow_mut().clear();
            Ok(())
        }

        fn key(&self, area: StorageArea, index: u32) -> Result<Option<String>, StorageBridgeError> {
            self.check_access(area)?;
            Ok(self
                .bucket(area)
                .borrow()
                .get(index as usize)
                .map(|(k, _)| k.clone()))
        }

        fn length(&self, area: StorageArea) -> Result<u32, StorageBridgeError> {
            self.check_access(area)?;
            Ok(self.bucket(area).borrow().len() as u32)
        }
    }

    #[test]
    fn storage_bridge_supports_full_api_quota_and_security_errors() {
        let page_url = Url::parse("http://127.0.0.1:8080/").unwrap();
        let loader = RecordingLoader::default();

        let bridge = Rc::new(MockStorageBridge::new(false, 2));
        let html = r#"<html><body><script>
            localStorage.setItem("a", "1");
            window.localStorage.b = "2";
            sessionStorage["s"] = "sess";
            console.log("len:" + localStorage.length);
            console.log("get:" + localStorage.getItem("a") + "," + localStorage["b"] + "," + localStorage.getItem("missing"));
            console.log("key:" + localStorage.key(0) + "," + localStorage.key(-1) + "," + localStorage.key(999));
            console.log("sess:" + sessionStorage.getItem("s") + "," + localStorage.getItem("s"));
            try {
                localStorage.setItem("c", "3");
                console.log("quota:missed");
            } catch (e) {
                console.log("quota:" + e);
            }
            localStorage.removeItem("a");
            console.log("after-rm:" + localStorage.length);
            localStorage.clear();
            console.log("after-clr:" + localStorage.length);
        </script></body></html>"#;
        let doc = Document::from_html_for_confined_renderer_with_storage(
            html,
            &page_url,
            &loader,
            Some(&page_url),
            bridge,
        );
        assert_eq!(
            doc.runtime.console,
            vec![
                "len:2",
                "get:1,2,null",
                "key:a,null,null",
                "sess:sess,null",
                "quota:QuotaExceededError: Storage quota exceeded",
                "after-rm:1",
                "after-clr:0",
            ]
        );

        let opaque_bridge = Rc::new(MockStorageBridge::new(true, 2));
        let opaque_html = r#"<html><body><script>
            try {
                var x = localStorage;
                console.log("local:missed");
            } catch (e) {
                console.log("local:" + e);
            }
            try {
                window.sessionStorage.setItem("k", "v");
                console.log("session:missed");
            } catch (e) {
                console.log("session:" + e);
            }
        </script></body></html>"#;
        let opaque_doc = Document::from_html_for_confined_renderer_with_storage(
            opaque_html,
            &page_url,
            &loader,
            Some(&page_url),
            opaque_bridge,
        );
        assert_eq!(
            opaque_doc.runtime.console,
            vec![
                "local:SecurityError: Storage is disabled for this origin",
                "session:SecurityError: Storage is disabled for this origin",
            ]
        );
    }

    #[test]
    fn js_exception_unwinding_stops_immediately_on_storage_security_error() {
        let page_url = Url::parse("http://127.0.0.1:8080/").unwrap();
        let loader = RecordingLoader::default();
        let opaque_bridge = Rc::new(MockStorageBridge::new(true, 2));
        let html = r#"<html><body><script>
            var log = [];
            function sideEffect(tag) { log.push("BAD:" + tag); return 1; }
            function cond() { log.push("BAD:cond"); return true; }
            function a() { log.push("BAD:a"); return 1; }
            function runCase(name, fn) {
                try {
                    fn();
                    log.push(name + ":missed");
                } catch (e) {
                    log.push(name + ":" + (("" + e).indexOf("SecurityError") === 0 ? "ok" : e));
                }
            }
            runCase("if", function() {
                if (localStorage) { sideEffect("if-cons"); }
                else { try { sideEffect("if-alt"); } catch (e) {} }
            });
            runCase("or", function() { localStorage || sideEffect("or"); });
            runCase("and", function() { localStorage && sideEffect("and"); });
            runCase("nullish", function() { localStorage ?? sideEffect("nullish"); });
            runCase("cond", function() { localStorage ? a() : sideEffect("cond-alt"); });
            runCase("for-init", function() {
                for (var s = localStorage; cond(); ) { sideEffect("for-body"); }
            });
            runCase("for-update", function() {
                var once = 0;
                for (; once === 0; localStorage) { once = 1; }
                sideEffect("after-for-update");
            });
            runCase("update", function() { localStorage.x++; });
            runCase("unary", function() { var u = !localStorage; sideEffect("after-unary"); });
            runCase("destruct", function() {
                var { foo } = localStorage;
                sideEffect("after-destruct");
            });
            console.log(log.join("|"));
        </script></body></html>"#;
        let doc = Document::from_html_for_confined_renderer_with_storage(
            html,
            &page_url,
            &loader,
            Some(&page_url),
            opaque_bridge,
        );
        assert_eq!(
            doc.runtime.console,
            vec!["if:ok|or:ok|and:ok|nullish:ok|cond:ok|for-init:ok|for-update:ok|update:ok|unary:ok|destruct:ok"]
        );
    }

    #[test]
    fn worker_storage_bridge_clears_access_cache_per_turn() {
        struct ToggleRoundtrip {
            deny: Cell<bool>,
            calls: Cell<usize>,
        }
        impl StorageRoundtrip for ToggleRoundtrip {
            fn storage_roundtrip(
                &self,
                request: IpcStorageRequest,
            ) -> Result<IpcStorageResponse, IpcError> {
                self.calls.set(self.calls.get() + 1);
                let (status, value) = if self.deny.get() {
                    (IpcStorageStatus::SecurityError, IpcStorageValue::None)
                } else {
                    (IpcStorageStatus::Ok, IpcStorageValue::None)
                };
                Ok(IpcStorageResponse {
                    tab_id: request.tab_id,
                    document_epoch: request.document_epoch,
                    request_id: request.request_id,
                    status,
                    value,
                })
            }
        }

        let rpc = Rc::new(ToggleRoundtrip {
            deny: Cell::new(false),
            calls: Cell::new(0),
        });
        let ipc_broken = Rc::new(Cell::new(false));
        let bridge = WorkerStorageBridge::new(rpc.clone(), 1, 1, ipc_broken);

        // Turn 1: prime local & session access caches.
        assert_eq!(bridge.check_access(StorageArea::Local), Ok(()));
        assert_eq!(bridge.check_access(StorageArea::Session), Ok(()));
        assert_eq!(rpc.calls.get(), 2);

        // While in the same turn, cache hits avoid extra IPC roundtrips.
        assert_eq!(bridge.check_access(StorageArea::Local), Ok(()));
        assert_eq!(rpc.calls.get(), 2);

        // Turn 2: simulate Broker navigating document_generation (deny=true)
        // and Worker clearing its cache at turn entry.
        rpc.deny.set(true);
        bridge.clear_access_cache();

        // Bare getter check_access must re-query Broker and return SecurityError.
        assert_eq!(
            bridge.check_access(StorageArea::Local),
            Err(StorageBridgeError::SecurityError)
        );
        assert_eq!(
            bridge.check_access(StorageArea::Session),
            Err(StorageBridgeError::SecurityError)
        );
        assert_eq!(rpc.calls.get(), 4);

        // Oversized pre-checks must also return SecurityError rather than QuotaExceeded/Ok.
        let huge_val = "x".repeat(MAX_IPC_STORAGE_VALUE_BYTES + 1);
        let huge_key = "k".repeat(MAX_IPC_STORAGE_KEY_BYTES + 1);
        assert_eq!(
            bridge.set_item(StorageArea::Local, "k", &huge_val),
            Err(StorageBridgeError::SecurityError)
        );
        assert_eq!(
            bridge.get_item(StorageArea::Session, &huge_key),
            Err(StorageBridgeError::SecurityError)
        );
        assert_eq!(
            bridge.remove_item(StorageArea::Local, &huge_key),
            Err(StorageBridgeError::SecurityError)
        );
        assert_eq!(rpc.calls.get(), 7);
    }
}
