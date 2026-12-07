//! Pure confined Renderer worker runtime.
//!
//! The worker owns HTML parsing, DOM construction, CSS collection, script
//! execution, image decoding, layout and paint. Element resource requests are
//! synchronously brokered over IPC; this process never opens sockets, reads
//! page-selected files, accesses the clipboard or spawns a child.

use std::io;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};

use sha2::{Digest, Sha256};

use crate::broker::u32_pixels_to_rgba;
use crate::document::{Document, PointerState};
use crate::input::{Key, KeyEvent, Modifiers};
use crate::ipc::{
    checked_rgba_len, decode_broker_message, encode_hex, read_raw_frame, send_renderer_message,
    BrokerToRenderer, ClipboardOperation, IpcError, RendererInputEvent, RendererToBroker,
};
use crate::net::{LoadError, Resource, ResourceLoader, SubresourceRequest, Url};
use crate::sandbox::{apply_worker_lockdown_at_startup, ConfinementReport};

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
    let rpc = BrokerRpcResourceLoader::new();
    let mut session: Option<RendererSession> = None;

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
                match RendererSession::new(tab_id, &url, &html, &css, &rpc) {
                    Ok(new_session) => {
                        let reply = new_session.render(width, height, return_pixels);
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
                        match current.dispatch_input(
                            &event,
                            &rpc,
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
                                            &rpc,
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
                rpc.send_message(&reply).map_err(io::Error::from)?;
            }
            BrokerToRenderer::ClipboardResponse { .. }
            | BrokerToRenderer::SubresourceResponse { .. }
            | BrokerToRenderer::SubresourceDenied { .. } => {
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

struct RendererSession {
    tab_id: u64,
    document: Document,
    scroll_y: f32,
}

impl RendererSession {
    fn new(
        tab_id: u64,
        url: &str,
        html: &str,
        css: &str,
        loader: &dyn ResourceLoader,
    ) -> Result<Self, String> {
        let document_url =
            Url::parse(url).map_err(|error| format!("invalid document URL: {error}"))?;
        let mut document = Document::from_html_in_site_with_quiet_console(
            html,
            &document_url,
            loader,
            None,
            Some(&document_url),
            true,
        );
        if !css.trim().is_empty() {
            document.append_stylesheet_text(css);
        }
        Ok(Self {
            tab_id,
            document,
            scroll_y: 0.0,
        })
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
                        return self.form_submission(submission);
                    }
                } else if let Some(result) = self.handle_keyboard_submitter(&event) {
                    if let Some(submission) = result {
                        return self.form_submission(submission);
                    }
                } else {
                    let (action, prevented) = self.document.key_down_outcome(&event);
                    let requested = self.document.apply_pending_actions();
                    self.document.run_microtask_checkpoint();
                    if let Some(submission) = requested {
                        return self.form_submission(submission);
                    }
                    if let crate::document::PageAction::Submit(submission) = action {
                        return self.form_submission(submission);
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
                if let Some(target) = self.document.hit_test(*x as f32, *y as f32, width as f32) {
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
                    let click = {
                        let document = &mut self.document;
                        document
                            .runtime
                            .dispatch_event(&mut document.dom, &target, "click")
                    };
                    let submitted = self.document.apply_pending_actions();
                    self.document.run_microtask_checkpoint();
                    if let Some(submission) = submitted {
                        return self.form_submission(submission);
                    }
                    if !click.default_prevented {
                        let submit_context = self.submitter_for_activation(&target);
                        let valid =
                            submit_context
                                .as_ref()
                                .is_none_or(|(form_path, submitter_path)| {
                                    let skips_validation =
                                        crate::forms::submission_skips_validation(
                                            &self.document.dom,
                                            form_path,
                                            Some(submitter_path),
                                        );
                                    skips_validation || self.report_constraint_violations(form_path)
                                });
                        if valid {
                            let action = self.document.activate(&target);
                            let requested = self.document.apply_pending_actions();
                            self.document.run_microtask_checkpoint();
                            if let Some(submission) = requested {
                                return self.form_submission(submission);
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
                                return self.form_submission(submission);
                            }
                            if let Some(request) =
                                renderer_navigation_request(&self.document, self.tab_id, &target)
                            {
                                return request;
                            }
                        }
                    }
                }
            }
            RendererInputEvent::Scroll { delta_y } => {
                self.scroll_y = (self.scroll_y + *delta_y as f32).max(0.0);
            }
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
            let requested = self.document.apply_pending_actions();
            self.document.run_microtask_checkpoint();
            if let Some(submission) = requested {
                return self.form_submission(submission);
            }
        }
        self.document.refresh_images(loader);
        self.render(width, height, return_pixels)
    }

    fn form_submission(&self, submission: crate::forms::Submission) -> RendererToBroker {
        RendererToBroker::FormSubmission {
            tab_id: self.tab_id,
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

    fn render(&self, width: u32, height: u32, return_pixels: bool) -> RendererToBroker {
        if let Err(error) = checked_rgba_len(width, height) {
            return RendererToBroker::Error {
                code: 4,
                message: error.to_string(),
            };
        }
        let canvas = self.document.render(
            width as usize,
            height as usize,
            self.scroll_y,
            &PointerState::default(),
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
            sha256_hex: encode_hex(&hash),
            rgba_pixels: if return_pixels { rgba } else { Vec::new() },
        }
    }
}

fn renderer_navigation_request(
    document: &Document,
    tab_id: u64,
    path: &[usize],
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
    match RendererSession::new(tab_id, url, html, css, loader) {
        Ok(session) => session.render(width, height, return_pixels),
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
}
