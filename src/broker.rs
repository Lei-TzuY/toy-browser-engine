//! Trusted Browser (Broker) mediator, resource policy gate, and per-tab
//! confined Renderer lifecycle pool.
//!
//! Trust boundary rules enforced here:
//! - Every `tab_id` maps to at most one isolated [`ConfinedChild`] process
//!   (unique Windows AppContainer SID / independent Linux sandboxed process).
//! - Broker owns all credentials (`CookieJarRef`, `HstsCacheRef`), `local_root`
//!   confinement, CORP/CORS/SRI enforcement, and system clipboard access.
//! - Renderers have zero ambient network or filesystem privileges; every
//!   subresource request is authenticated against Broker-owned `TabSecurityContext`
//!   and any Renderer-forged `Cookie`/`Authorization`/`Origin`/`Referer`/`Sec-*`
//!   headers are stripped before dispatch.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::broker_fetch::{RendererFetchHost, RendererFetchOutcome};
use crate::broker_storage::{BrokerStorageStore, RendererStorageHost, StorageQuotaConfig};
use crate::cookie_network::CookieJarRef;
use crate::cookie_same_site::SameSiteRequestContext;
use crate::cross_origin_resource_policy::{CorpOriginRelation, CrossOriginEmbedderPolicy};
use crate::document_policy_container::DocumentPolicyContainer;
use crate::eventloop::Clock;
use crate::fetch_metadata::{
    apply_fetch_metadata_headers, FetchMetadataDestination, FetchMetadataMode, FetchMetadataSite,
};
use crate::hsts_network::HstsCacheRef;
use crate::integrity_policy::{IntegrityPolicyDestination, IntegrityPolicyRequestMode};
use crate::integrity_policy_headers::IntegrityPolicyContainer;
use crate::integrity_policy_reporting::{
    build_coep_violation_reports, build_integrity_violation_reports, IntegrityViolationReport,
};
use crate::ipc::{
    checked_rgba_len, BrokerToRenderer, ClipboardOperation, IpcError, IpcFetchResponse,
    RendererInputEvent, RendererToBroker, MAX_IPC_CLIPBOARD_TEXT_BYTES, MAX_IPC_SUBRESOURCE_BYTES,
    MSG_FETCH_ABORT, MSG_FETCH_REQUEST,
};
use crate::net::scope::Requester;
use crate::net::{FetchRequest, FetchResponse, HeaderMap, Method, Origin, ResourceLoader, Url};
use crate::redirect_policy::RedirectPlanner;
use crate::reporting_coordinator::ReportingCoordinator;
use crate::sandbox::{ConfinedChild, ConfinementConfig, ConfinementReport};
use crate::subresource_cors::validate_subresource_cors_response_with_origin;
use crate::subresource_integrity_policy::{
    enforce_subresource_integrity, evaluate_subresource_integrity_policy, is_ineligible_no_cors_sri,
};

/// Render result validated by the Broker from an isolated Renderer worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabRenderOutcome {
    pub tab_id: u64,
    pub worker_pid: u32,
    pub width: u32,
    pub height: u32,
    pub non_white_pixels: u32,
    pub next_wakeup_ms: Option<u32>,
    pub sha256_hex: String,
    pub rgba_pixels: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RendererNavigationRequest {
    pub tab_id: u64,
    pub url: Url,
    pub referrerpolicy: Option<String>,
    pub rel: Option<String>,
}

/// Narrow Broker-owned system clipboard capability. Confined Renderers never
/// receive an implementation; they can only request one operation in response
/// to a matching explicit keyboard gesture.
pub trait ClipboardAccess {
    fn get_text(&mut self) -> Option<String>;
    fn set_text(&mut self, text: &str) -> bool;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabInputOutcome {
    Rendered(TabRenderOutcome),
    NavigationRequested(RendererNavigationRequest),
    FormSubmission(crate::forms::Submission),
}

/// Per-tab lifecycle state tracked inside [`TabRendererPool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RendererLifecycleState {
    Starting,
    Ready,
    Crashed { reason: String },
    TimedOut,
    Respawning,
    Closed,
}

/// Broker-owned security context for one committed document in a tab.
///
/// The Renderer never chooses its own origin, `local_root`, cookie jar, or HSTS
/// state; Broker binds this context deterministically when committing a load.
#[derive(Clone)]
pub struct TabSecurityContext {
    pub tab_id: u64,
    pub committed_url: Url,
    pub committed_origin: Origin,
    pub local_root: Option<Url>,
    pub cookie_jar: CookieJarRef,
    pub hsts_cache: HstsCacheRef,
    pub policy_container: DocumentPolicyContainer,
    pub integrity_policy: IntegrityPolicyContainer,
    pub now_ms: u64,
    /// Broker document generation this context was built for. Renderer
    /// `fetch()` and storage requests run only while it still names the
    /// committed document.
    pub document_generation: u64,
    /// When `true`, the Broker treats this document as having an opaque storage
    /// origin (e.g. sandboxed iframe/document) and rejects storage with
    /// `SecurityError`.
    pub storage_opaque: bool,
}

impl TabSecurityContext {
    pub fn from_document_url(
        tab_id: u64,
        committed_url: Url,
        site_root: Option<&Url>,
        cookie_jar: CookieJarRef,
        hsts_cache: HstsCacheRef,
    ) -> Self {
        let requester = Requester::new(&committed_url, site_root);
        let local_root = requester.local_root().cloned();
        let committed_origin = Origin::of(&committed_url);
        let now_ms = if hsts_cache.borrow().has_bound_clock() {
            hsts_cache.borrow().effective_now_ms(0)
        } else if cookie_jar.borrow().has_bound_clock() {
            cookie_jar.borrow().effective_now_ms(0)
        } else {
            0
        };
        Self {
            tab_id,
            committed_url,
            committed_origin,
            local_root,
            cookie_jar,
            hsts_cache,
            policy_container: DocumentPolicyContainer::default(),
            integrity_policy: IntegrityPolicyContainer::default(),
            now_ms,
            document_generation: 0,
            storage_opaque: false,
        }
    }

    /// Record which committed Broker document this context describes.
    pub fn with_document_generation(mut self, document_generation: u64) -> Self {
        self.document_generation = document_generation;
        self
    }

    /// Mark this document as having an opaque origin for Web Storage.
    pub fn with_storage_opaque(mut self, opaque: bool) -> Self {
        self.storage_opaque = opaque;
        self
    }

    /// Override the monotonic fallback timestamp used when caches have no bound session clock.
    pub fn with_now_ms(mut self, now_ms: u64) -> Self {
        self.now_ms = now_ms;
        self
    }

    /// Bind this context (and any unbound session caches) to a shared monotonic session clock.
    pub fn with_clock(mut self, clock: Rc<dyn Clock>) -> Self {
        if !self.hsts_cache.borrow().has_bound_clock() {
            self.hsts_cache.borrow_mut().bind_clock(clock.clone());
        }
        if !self.cookie_jar.borrow().has_bound_clock() {
            self.cookie_jar.borrow_mut().bind_clock(clock.clone());
        }
        self.now_ms = clock.now_ms().max(0.0) as u64;
        self
    }

    /// Bind policy containers parsed from the final response that committed
    /// this document. The Renderer never supplies these values.
    pub fn with_committed_policies(
        mut self,
        policy_container: &DocumentPolicyContainer,
        integrity_policy: &IntegrityPolicyContainer,
    ) -> Self {
        self.policy_container = policy_container.clone();
        self.integrity_policy = integrity_policy.clone();
        self
    }
}

/// Validates and mediates subresource requests coming over IPC from Renderers.
pub struct BrokerResourceMediator {
    loader: Arc<dyn ResourceLoader>,
    reporting: Option<Rc<RefCell<ReportingCoordinator>>>,
}

impl BrokerResourceMediator {
    pub fn new(loader: Arc<dyn ResourceLoader>) -> Self {
        Self {
            loader,
            reporting: None,
        }
    }

    /// Attach the active committed-document Reporting API coordinator.
    pub fn with_reporting(mut self, reporting: Rc<RefCell<ReportingCoordinator>>) -> Self {
        self.reporting = Some(reporting);
        self
    }

    fn enqueue_reports(&self, reports: Vec<IntegrityViolationReport>) {
        if reports.is_empty() {
            return;
        }
        let Some(reporting) = &self.reporting else {
            return;
        };

        reporting.borrow_mut().enqueue_reports(reports);
    }

    /// Evaluate a Renderer's `RequestSubresource` strictly under Broker policy.
    ///
    /// Returns [`BrokerToRenderer::SubresourceResponse`] with immutable bytes
    /// (zero response `Set-Cookie` headers) or [`BrokerToRenderer::SubresourceDenied`].
    pub fn handle_subresource_request(
        &self,
        expected_tab_id: u64,
        ctx: &TabSecurityContext,
        request: &RendererToBroker,
    ) -> BrokerToRenderer {
        let RendererToBroker::RequestSubresource {
            tab_id,
            request_id,
            url,
            destination,
            mode,
            integrity,
            extra_headers,
        } = request
        else {
            return BrokerToRenderer::SubresourceDenied {
                request_id: 0,
                reason: "invalid message variant for resource mediation".into(),
            };
        };

        // 1. Cross-tab confused-deputy guard: pipe belongs strictly to `expected_tab_id`.
        if *tab_id != expected_tab_id || expected_tab_id != ctx.tab_id {
            return BrokerToRenderer::SubresourceDenied {
                request_id: *request_id,
                reason: format!(
                    "cross-tab spoofing rejected: expected tab {}, got {}",
                    ctx.tab_id, tab_id
                ),
            };
        }

        // 2. Validate & sanitize Renderer-supplied headers (reject CRLF/NUL/invalid
        // names with SubresourceDenied; NEVER use insert_raw on untrusted headers).
        let mut base_sanitized = HeaderMap::new();
        for (k, v) in extra_headers {
            let norm_name = match HeaderMap::normalize_name(k) {
                Ok(n) => n,
                Err(err) => {
                    return BrokerToRenderer::SubresourceDenied {
                        request_id: *request_id,
                        reason: format!("invalid renderer header name: {err}"),
                    };
                }
            };
            let norm_val = match HeaderMap::normalize_value(v) {
                Ok(val) => val,
                Err(err) => {
                    return BrokerToRenderer::SubresourceDenied {
                        request_id: *request_id,
                        reason: format!("invalid renderer header value: {err}"),
                    };
                }
            };
            if !is_forbidden_renderer_header(&norm_name) {
                if let Err(err) = base_sanitized.set(&norm_name, &norm_val) {
                    return BrokerToRenderer::SubresourceDenied {
                        request_id: *request_id,
                        reason: format!("invalid renderer header: {err}"),
                    };
                }
            }
        }

        // 3. Parse URL & execute single-hop Broker-mediated policy loop across redirects.
        let Ok(parsed_url) = Url::parse(url) else {
            return BrokerToRenderer::SubresourceDenied {
                request_id: *request_id,
                reason: format!("invalid URL rejected by Broker: {url}"),
            };
        };

        let requester = Requester::new(&ctx.committed_url, ctx.local_root.as_ref());
        let dest = parse_fetch_destination(destination);
        let fetch_mode = parse_fetch_mode(mode);
        let crossorigin_attr = match mode.as_str() {
            "cors" => Some("anonymous"),
            "cors-credentials" => Some("use-credentials"),
            _ => None,
        };
        let include_creds = matches!(
            mode.as_str(),
            "same-origin" | "cors-credentials" | "no-cors"
        );
        let sri_dest = match destination.as_str() {
            "script" => IntegrityPolicyDestination::Script,
            "style" => IntegrityPolicyDestination::Style,
            _ => IntegrityPolicyDestination::Other,
        };
        // Integrity-Policy is a request preflight. Its exception is based on
        // the request's actual Fetch mode, not whether the eventual response URL
        // happens to be same-origin after redirects.
        let sri_mode = match mode.as_str() {
            "cors" | "cors-credentials" => IntegrityPolicyRequestMode::Cors,
            "same-origin" => IntegrityPolicyRequestMode::SameOrigin,
            "no-cors" => IntegrityPolicyRequestMode::NoCors,
            _ => IntegrityPolicyRequestMode::Other,
        };
        let integrity_metadata = integrity.as_deref().unwrap_or("");
        let parsed_integrity = crate::fetch_integrity::parse_integrity_metadata(integrity_metadata);
        let mut integrity_policy_evaluated = false;
        let mut sri_is_local = false;

        let mut planner = RedirectPlanner::default();
        let mut hop_url = parsed_url;
        let mut initial_effective_url: Option<Url> = None;
        let mut tainted_origin = false;
        let mut chain_same_site = true;
        // Updated for each redirect hop; COEP credentialless changes the
        // credentials mode only for cross-origin no-CORS requests.
        let mut final_request_includes_credentials;
        let mut final_report_only_request_includes_credentials;

        let response: FetchResponse = loop {
            if planner.followed() == 0 {
                if !matches!(hop_url.scheme(), "http" | "https" | "file" | "demo") {
                    return BrokerToRenderer::SubresourceDenied {
                        request_id: *request_id,
                        reason: format!("unsupported subresource scheme: {}", hop_url.scheme()),
                    };
                }
                if hop_url.scheme() == "demo" && ctx.committed_url.scheme() != "demo" {
                    return BrokerToRenderer::SubresourceDenied {
                        request_id: *request_id,
                        reason: format!(
                            "a {} document cannot load browser-internal demo:// resources",
                            ctx.committed_url.scheme()
                        ),
                    };
                }
            } else if !matches!(hop_url.scheme(), "http" | "https") {
                return BrokerToRenderer::SubresourceDenied {
                    request_id: *request_id,
                    reason: format!(
                        "unsupported redirect subresource scheme: {}",
                        hop_url.scheme()
                    ),
                };
            }

            // Apply Broker-owned HSTS upgrade for HTTP targets BEFORE authorization.
            let effective_url = if hop_url.scheme() == "http" {
                ctx.hsts_cache
                    .borrow_mut()
                    .upgrade_url_purging(&hop_url, ctx.now_ms)
            } else {
                hop_url
            };
            if initial_effective_url.is_none() {
                initial_effective_url = Some(effective_url.clone());
            }

            if let Err(err) = requester.authorize(&effective_url) {
                return BrokerToRenderer::SubresourceDenied {
                    request_id: *request_id,
                    reason: format!("broker authorization denied: {err}"),
                };
            }

            let target_origin = Origin::of(&effective_url);
            if mode == "same-origin" && target_origin != ctx.committed_origin {
                return BrokerToRenderer::SubresourceDenied {
                    request_id: *request_id,
                    reason: "same-origin subresource policy denied cross-origin target".into(),
                };
            }

            if !integrity_policy_evaluated {
                sri_is_local = (effective_url.scheme() == "file"
                    && ctx.committed_url.scheme() == "file")
                    || (effective_url.scheme() == "demo" && ctx.committed_url.scheme() == "demo");
                let integrity_decision = evaluate_subresource_integrity_policy(
                    &ctx.integrity_policy,
                    sri_dest,
                    integrity_metadata,
                    sri_mode,
                    sri_is_local,
                );
                let integrity_reports = build_integrity_violation_reports(
                    &ctx.committed_url,
                    &effective_url,
                    sri_dest,
                    integrity_decision,
                    &ctx.integrity_policy.enforced,
                    &ctx.integrity_policy.report_only,
                );
                self.enqueue_reports(integrity_reports);
                integrity_policy_evaluated = true;

                if integrity_decision.blocked {
                    return BrokerToRenderer::SubresourceDenied {
                        request_id: *request_id,
                        reason: "SRI/Integrity-Policy denied resource: PolicyBlocked".into(),
                    };
                }
            }

            // Reject cross-origin no-CORS requests carrying integrity metadata
            // before network dispatch (and on every redirect hop) so callers
            // cannot use SRI as an authenticated opaque-response hash oracle.
            if is_ineligible_no_cors_sri(
                !parsed_integrity.is_absent,
                crossorigin_attr.is_none(),
                (effective_url.scheme() == "file" && ctx.committed_url.scheme() == "file")
                    || (effective_url.scheme() == "demo" && ctx.committed_url.scheme() == "demo"),
                tainted_origin || target_origin != ctx.committed_origin,
            ) {
                return BrokerToRenderer::SubresourceDenied {
                    request_id: *request_id,
                    reason:
                        "cross-origin no-cors subresource with integrity metadata requires CORS"
                            .into(),
                };
            }

            let credentialless_no_cors = mode == "no-cors"
                && target_origin != ctx.committed_origin
                && ctx.policy_container.embedder_policy.policy
                    == CrossOriginEmbedderPolicy::Credentialless;
            let report_only_credentialless_no_cors = mode == "no-cors"
                && target_origin != ctx.committed_origin
                && ctx.policy_container.embedder_policy_report_only.policy
                    == CrossOriginEmbedderPolicy::Credentialless;
            let hop_includes_credentials = include_creds && !credentialless_no_cors;
            final_request_includes_credentials = hop_includes_credentials;
            final_report_only_request_includes_credentials =
                hop_includes_credentials && !report_only_credentialless_no_cors;

            if effective_url.scheme() == "file" {
                let Some(root) = ctx.local_root.as_ref() else {
                    return BrokerToRenderer::SubresourceDenied {
                        request_id: *request_id,
                        reason: "non-file document cannot read file:// resources".into(),
                    };
                };
                match self.loader.load_within(&effective_url, root) {
                    Ok(res) => {
                        let mime = res.effective_mime().to_string();
                        break FetchResponse::synthetic(res.url, 200, Some(&mime), res.bytes);
                    }
                    Err(err) => {
                        return BrokerToRenderer::SubresourceDenied {
                            request_id: *request_id,
                            reason: format!("confined file load denied: {err}"),
                        };
                    }
                }
            }

            let hop_same_origin = ctx.committed_origin == target_origin;
            let hop_same_site = effective_url.scheme() == ctx.committed_url.scheme()
                && effective_url
                    .host()
                    .eq_ignore_ascii_case(ctx.committed_url.host());
            chain_same_site = chain_same_site && hop_same_site;

            let site_rel = if !tainted_origin && hop_same_origin {
                FetchMetadataSite::SameOrigin
            } else if chain_same_site {
                FetchMetadataSite::SameSite
            } else {
                FetchMetadataSite::CrossSite
            };

            let mut req = FetchRequest::new(
                effective_url.clone(),
                Method::Get,
                base_sanitized.clone(),
                None,
            );
            if mode == "same-origin" {
                req.initiator = Some(ctx.committed_origin.clone());
            }
            apply_fetch_metadata_headers(&mut req, site_rel, fetch_mode, dest, false);
            let current_request_origin: Option<&Origin> = if tainted_origin {
                None
            } else {
                Some(&ctx.committed_origin)
            };
            if matches!(mode.as_str(), "cors" | "cors-credentials") {
                let origin_val = current_request_origin
                    .map(Origin::header_value)
                    .unwrap_or_else(|| "null".to_string());
                req.headers.insert_raw("origin", &origin_val);
            }
            if hop_includes_credentials && matches!(effective_url.scheme(), "http" | "https") {
                let ss_ctx = SameSiteRequestContext::new(chain_same_site, false, Method::Get);
                if let Some(cookie_hdr) = ctx
                    .cookie_jar
                    .borrow()
                    .get_http_cookie_header_for_context(&effective_url, ctx.now_ms, ss_ctx)
                {
                    req.headers.insert_raw("cookie", &cookie_hdr);
                }
            }

            let mut resp = match self.loader.fetch_once(&req) {
                Ok(r) => r,
                Err(err) => {
                    return BrokerToRenderer::SubresourceDenied {
                        request_id: *request_id,
                        reason: format!("broker network fetch failed: {err}"),
                    };
                }
            };

            // Absorb Set-Cookie and STS strictly inside Broker; NEVER return cookies to Renderer.
            if matches!(resp.url.scheme(), "http" | "https") {
                if hop_includes_credentials {
                    let set_cookies: Vec<String> = resp
                        .headers
                        .iter()
                        .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
                        .map(|(_, value)| value.to_string())
                        .collect();
                    if !set_cookies.is_empty() {
                        let mut jar = ctx.cookie_jar.borrow_mut();
                        for value in set_cookies {
                            jar.store_set_cookie(&value, &resp.url, ctx.now_ms);
                        }
                    }
                }
                let first_sts = resp
                    .headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("strict-transport-security"))
                    .map(|(_, value)| value.to_string());
                if let Some(value) = first_sts {
                    ctx.hsts_cache
                        .borrow_mut()
                        .observe_response(&resp.url, &value, ctx.now_ms);
                }
            }
            resp.headers.delete("set-cookie");

            match planner.next_request(&req, &resp) {
                Ok(None) => {
                    if planner.followed() > 0 {
                        resp.redirected = true;
                    }
                    break resp;
                }
                Err(err) => {
                    return BrokerToRenderer::SubresourceDenied {
                        request_id: *request_id,
                        reason: format!("broker redirect denied: {err}"),
                    };
                }
                Ok(Some(next_req)) => {
                    if crossorigin_attr.is_some() {
                        if let Err(err) = validate_subresource_cors_response_with_origin(
                            current_request_origin,
                            crossorigin_attr,
                            &resp,
                        ) {
                            return BrokerToRenderer::SubresourceDenied {
                                request_id: *request_id,
                                reason: format!("redirect CORS check denied: {err}"),
                            };
                        }
                    }
                    tainted_origin |= Origin::of(&req.url) != Origin::of(&next_req.url);
                    hop_url = next_req.url;
                }
            }
        };

        // 4. Enforce CORS for cors modes on final response.
        let final_request_origin: Option<&Origin> = if tainted_origin {
            None
        } else {
            Some(&ctx.committed_origin)
        };
        if let Err(err) = validate_subresource_cors_response_with_origin(
            final_request_origin,
            crossorigin_attr,
            &response,
        ) {
            return BrokerToRenderer::SubresourceDenied {
                request_id: *request_id,
                reason: err.to_string(),
            };
        }

        // 5. Enforce CORP / COEP for no-cors responses (Blocks CORP: same-origin cross-origin leaks).
        let target_origin = Origin::of(&response.url);
        let relation = if ctx.committed_origin == target_origin {
            CorpOriginRelation::SameOrigin
        } else if response.url.scheme() == ctx.committed_url.scheme()
            && response
                .url
                .host()
                .eq_ignore_ascii_case(ctx.committed_url.host())
        {
            CorpOriginRelation::SameSite
        } else {
            CorpOriginRelation::CrossSite
        };
        let init_https = ctx.committed_url.scheme() == "https";
        let resp_https = response.url.scheme() == "https";
        let mut coep_denied = false;
        if crossorigin_attr.is_none() {
            let corp_res = ctx
                .policy_container
                .check_no_cors_response_with_report_only_credentials(
                    &response.headers,
                    relation,
                    init_https,
                    resp_https,
                    final_request_includes_credentials,
                    final_report_only_request_includes_credentials,
                    false,
                );
            let blocked_url = initial_effective_url.as_ref().unwrap_or(&response.url);
            let coep_reports = build_coep_violation_reports(
                &ctx.committed_url,
                blocked_url,
                dest.as_str(),
                corp_res.enforced_violation,
                corp_res.report_only_violation,
                ctx.policy_container.embedder_policy.report_to.as_deref(),
                ctx.policy_container
                    .embedder_policy_report_only
                    .report_to
                    .as_deref(),
            );
            self.enqueue_reports(coep_reports);
            coep_denied = !corp_res.allowed;
        }

        // 6. Verify SRI bytes after the request-time Integrity-Policy gate.
        // Defense-in-depth: never hash an opaque cross-origin no-CORS response.
        if is_ineligible_no_cors_sri(
            !parsed_integrity.is_absent,
            crossorigin_attr.is_none(),
            sri_is_local,
            tainted_origin || target_origin != ctx.committed_origin,
        ) {
            return BrokerToRenderer::SubresourceDenied {
                request_id: *request_id,
                reason: "cross-origin no-cors subresource with integrity metadata requires CORS"
                    .into(),
            };
        }
        if let Err(err) = enforce_subresource_integrity(
            &ctx.integrity_policy,
            sri_dest,
            integrity_metadata,
            sri_mode,
            sri_is_local,
            &response.body,
        ) {
            return BrokerToRenderer::SubresourceDenied {
                request_id: *request_id,
                reason: format!("SRI/Integrity-Policy denied resource: {err:?}"),
            };
        }

        if coep_denied {
            return BrokerToRenderer::SubresourceDenied {
                request_id: *request_id,
                reason: "CORP/COEP policy blocked cross-origin subresource".into(),
            };
        }

        if response.body.len() > MAX_IPC_SUBRESOURCE_BYTES {
            return BrokerToRenderer::SubresourceDenied {
                request_id: *request_id,
                reason: format!(
                    "subresource exceeds MAX_IPC_SUBRESOURCE_BYTES ({})",
                    MAX_IPC_SUBRESOURCE_BYTES
                ),
            };
        }

        let mime = response
            .headers
            .get("content-type")
            .unwrap_or_else(|| "application/octet-stream".into());
        BrokerToRenderer::SubresourceResponse {
            request_id: *request_id,
            status: response.status,
            mime,
            body: response.body,
        }
    }
}

fn is_forbidden_renderer_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    HeaderMap::is_forbidden(&lower)
        || matches!(
            lower.as_str(),
            "cookie"
                | "cookie2"
                | "set-cookie"
                | "authorization"
                | "proxy-authorization"
                | "host"
                | "origin"
                | "referer"
                | "connection"
                | "content-length"
                | "transfer-encoding"
                | "user-agent"
        )
        || lower.starts_with("sec-")
        || lower.starts_with("proxy-")
        || lower.starts_with("x-forwarded-")
}

fn parse_fetch_destination(s: &str) -> FetchMetadataDestination {
    match s {
        "style" => FetchMetadataDestination::Style,
        "script" => FetchMetadataDestination::Script,
        "image" => FetchMetadataDestination::Image,
        "document" => FetchMetadataDestination::Document,
        _ => FetchMetadataDestination::Empty,
    }
}

fn parse_fetch_mode(s: &str) -> FetchMetadataMode {
    match s {
        "cors" | "cors-credentials" => FetchMetadataMode::Cors,
        "same-origin" => FetchMetadataMode::SameOrigin,
        "navigate" => FetchMetadataMode::Navigate,
        _ => FetchMetadataMode::NoCors,
    }
}

struct ManagedTabRenderer {
    tab_id: u64,
    state: RendererLifecycleState,
    child: Option<ConfinedChild>,
    confinement: Option<ConfinementReport>,
    /// RenderDocument messages sent to this Worker process; mirrors the
    /// Worker's own count and names the current Renderer document.
    document_epoch: u64,
    /// Broker-mediated `fetch()` state for this Worker.
    fetch: RendererFetchHost,
    /// Broker-mediated Web Storage validator for this Worker.
    storage: RendererStorageHost,
}

impl ManagedTabRenderer {
    fn new(
        tab_id: u64,
        state: RendererLifecycleState,
        child: Option<ConfinedChild>,
        confinement: Option<ConfinementReport>,
    ) -> Self {
        Self {
            tab_id,
            state,
            child,
            confinement,
            document_epoch: 0,
            fetch: RendererFetchHost::new(),
            storage: RendererStorageHost::new(),
        }
    }
}

/// Validate and record one Renderer fetch message for the Worker that owns
/// `fetch`. An error is a protocol violation; the caller fails the Worker
/// closed.
fn accept_fetch_message(
    fetch: &mut RendererFetchHost,
    document_epoch: u64,
    tab_id: u64,
    ctx: &TabSecurityContext,
    message: RendererToBroker,
) -> Result<(), IpcError> {
    match message {
        RendererToBroker::FetchRequest(request) => {
            if request.tab_id != tab_id || tab_id != ctx.tab_id {
                return Err(IpcError::UnauthorizedMessage(MSG_FETCH_REQUEST));
            }
            if request.document_epoch != document_epoch {
                return Err(IpcError::UnauthorizedMessage(MSG_FETCH_REQUEST));
            }
            fetch.admit(request, ctx.document_generation)
        }
        RendererToBroker::FetchAbort {
            tab_id: got_tab,
            document_epoch: got_epoch,
            fetch_id,
        } => {
            if got_tab != tab_id || tab_id != ctx.tab_id || got_epoch != document_epoch {
                return Err(IpcError::UnauthorizedMessage(MSG_FETCH_ABORT));
            }
            fetch.abort(got_epoch, fetch_id)
        }
        _ => Err(IpcError::UnknownMessageType(0)),
    }
}

/// Broker coordinator managing one isolated OS-confined Renderer per tab.
pub struct TabRendererPool {
    worker_exe: PathBuf,
    max_renderers: usize,
    base_timeout: Duration,
    renderers: HashMap<u64, ManagedTabRenderer>,
    storage: BrokerStorageStore,
    nonce_seq: u64,
}

impl TabRendererPool {
    pub fn new(worker_exe: impl Into<PathBuf>, max_renderers: usize) -> Self {
        Self {
            worker_exe: worker_exe.into(),
            max_renderers: max_renderers.max(1),
            base_timeout: Duration::from_secs(5),
            renderers: HashMap::new(),
            storage: BrokerStorageStore::new(),
            nonce_seq: 1,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.base_timeout = timeout;
        self
    }

    /// Update the per-turn IPC timeout for subsequent turns.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.base_timeout = timeout;
    }

    /// Override the Broker-enforced Web Storage quota configuration.
    pub fn with_storage_quota(mut self, quota: StorageQuotaConfig) -> Self {
        self.storage = BrokerStorageStore::with_quota(quota);
        self
    }

    /// Inspect the Broker-owned Web Storage store.
    pub fn storage(&self) -> &BrokerStorageStore {
        &self.storage
    }

    /// Mutably access the Broker-owned Web Storage store.
    pub fn storage_mut(&mut self) -> &mut BrokerStorageStore {
        &mut self.storage
    }

    /// Locate `renderer_worker` / `renderer_worker.exe` beside the running binary
    /// or inside the Cargo target directory.
    pub fn resolve_default_worker_exe() -> Option<PathBuf> {
        let name = if cfg!(target_os = "windows") {
            "renderer_worker.exe"
        } else {
            "renderer_worker"
        };
        if let Ok(cur) = std::env::current_exe() {
            if let Some(dir) = cur.parent() {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
                if let Some(parent) = dir.parent() {
                    let candidate2 = parent.join(name);
                    if candidate2.is_file() {
                        return Some(candidate2);
                    }
                }
            }
        }
        None
    }

    pub fn active_count(&self) -> usize {
        self.renderers
            .values()
            .filter(|r| {
                matches!(
                    r.state,
                    RendererLifecycleState::Ready | RendererLifecycleState::Starting
                )
            })
            .count()
    }

    pub fn state(&self, tab_id: u64) -> Option<&RendererLifecycleState> {
        self.renderers.get(&tab_id).map(|r| &r.state)
    }

    pub fn worker_pid(&self, tab_id: u64) -> Option<u32> {
        self.renderers
            .get(&tab_id)
            .and_then(|r| r.child.as_ref().map(ConfinedChild::pid))
    }

    pub fn confinement(&self, tab_id: u64) -> Option<&ConfinementReport> {
        self.renderers
            .get(&tab_id)
            .and_then(|r| r.confinement.as_ref())
    }

    /// Ensure tab `tab_id` has a live, handshake-verified confined Renderer.
    pub fn ensure_ready(&mut self, tab_id: u64) -> Result<&ConfinementReport, String> {
        let already_ready = matches!(
            self.renderers.get(&tab_id),
            Some(entry) if matches!(entry.state, RendererLifecycleState::Ready)
        );
        if already_ready {
            return Ok(self.renderers[&tab_id]
                .confinement
                .as_ref()
                .expect("ready entry has report"));
        }
        let needs_spawn = !self.renderers.contains_key(&tab_id);

        if needs_spawn && self.renderers.len() >= self.max_renderers {
            return Err(format!(
                "renderer pool capacity limit reached ({})",
                self.max_renderers
            ));
        }

        let mut cfg = ConfinementConfig::for_tab(tab_id);
        cfg.ipc_timeout = self.base_timeout;
        let mut child = ConfinedChild::spawn(&self.worker_exe, &cfg)
            .map_err(|e| format!("failed spawning confined renderer for tab {tab_id}: {e}"))?;
        let nonce = self.nonce_seq;
        self.nonce_seq += 1;
        let report = match child.handshake(nonce) {
            Ok(rep) => rep,
            Err(err) => {
                child.terminate_now();
                self.renderers.insert(
                    tab_id,
                    ManagedTabRenderer::new(
                        tab_id,
                        RendererLifecycleState::Crashed {
                            reason: err.to_string(),
                        },
                        None,
                        None,
                    ),
                );
                return Err(format!("renderer handshake failed for tab {tab_id}: {err}"));
            }
        };

        if !report.satisfies_required_isolation() {
            let reason = format!("required OS isolation policy was not established: {report:?}");
            child.terminate_now();
            self.renderers.insert(
                tab_id,
                ManagedTabRenderer::new(
                    tab_id,
                    RendererLifecycleState::Crashed {
                        reason: reason.clone(),
                    },
                    None,
                    Some(report),
                ),
            );
            return Err(format!(
                "renderer admission denied for tab {tab_id}; refusing to run untrusted content: {reason}"
            ));
        }

        self.renderers.insert(
            tab_id,
            ManagedTabRenderer::new(
                tab_id,
                RendererLifecycleState::Ready,
                Some(child),
                Some(report),
            ),
        );
        Ok(self.renderers[&tab_id].confinement.as_ref().unwrap())
    }

    /// Render `(html, css)` for `tab_id` in its isolated sandboxed Renderer,
    /// mediating any `RequestSubresource` requests through `mediator`.
    pub fn render_tab(
        &mut self,
        tab_id: u64,
        ctx: &TabSecurityContext,
        mediator: Option<&BrokerResourceMediator>,
        html: &str,
        css: &str,
        width: u32,
        height: u32,
        return_pixels: bool,
    ) -> Result<TabRenderOutcome, String> {
        let _ = checked_rgba_len(width, height).map_err(|e| e.to_string())?;
        self.ensure_ready(tab_id)?;

        let turn_timeout = self.base_timeout;
        let turn_deadline = Instant::now() + turn_timeout;
        let entry = self.renderers.get_mut(&tab_id).unwrap();
        let pid = entry.child.as_ref().map(ConfinedChild::pid).unwrap_or(0);
        // A new Renderer document: every outstanding fetch of the previous
        // one is aborted and its undelivered answers are dropped.
        entry.document_epoch = entry.document_epoch.wrapping_add(1);
        entry
            .fetch
            .begin_document(entry.document_epoch, ctx.document_generation);
        entry
            .storage
            .begin_document(entry.document_epoch, ctx.document_generation);
        entry.storage.begin_turn();
        let child = entry.child.as_mut().expect("ready entry must have child");

        let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
            Ok(d) => d,
            Err(err) => return Err(Self::fail_entry(entry, err)),
        };
        if let Err(err) = child.send_with_timeout(
            &BrokerToRenderer::RenderDocument {
                tab_id,
                url: ctx.committed_url.to_string(),
                html: html.to_string(),
                css: css.to_string(),
                width,
                height,
                return_pixels,
            },
            remaining,
        ) {
            return Err(Self::fail_entry(entry, err));
        }

        loop {
            let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
                Ok(d) => d,
                Err(err) => return Err(Self::fail_entry(entry, err)),
            };
            match child.recv_timeout(remaining) {
                Ok(RendererToBroker::RenderResult {
                    tab_id: got_tab,
                    width: rw,
                    height: rh,
                    non_white_pixels,
                    next_wakeup_ms,
                    sha256_hex,
                    rgba_pixels,
                }) => {
                    if got_tab != tab_id || rw != width || rh != height {
                        return Err(Self::fail_entry(
                            entry,
                            IpcError::UnauthorizedMessage(0x0013),
                        ));
                    }
                    return Ok(TabRenderOutcome {
                        tab_id,
                        worker_pid: pid,
                        width: rw,
                        height: rh,
                        non_white_pixels,
                        next_wakeup_ms,
                        sha256_hex,
                        rgba_pixels,
                    });
                }
                Ok(req @ RendererToBroker::RequestSubresource { .. }) => {
                    let reply = match mediator {
                        Some(m) => m.handle_subresource_request(tab_id, ctx, &req),
                        None => BrokerToRenderer::SubresourceDenied {
                            request_id: 0,
                            reason: "no BrokerResourceMediator wired".into(),
                        },
                    };
                    let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
                        Ok(d) => d,
                        Err(err) => return Err(Self::fail_entry(entry, err)),
                    };
                    if let Err(err) = child.send_with_timeout(&reply, remaining) {
                        return Err(Self::fail_entry(entry, err));
                    }
                }
                Ok(RendererToBroker::NavigationRequest { .. }) => {
                    return Err(Self::fail_entry(
                        entry,
                        IpcError::UnauthorizedMessage(0x0016),
                    ));
                }
                Ok(RendererToBroker::FormSubmission { .. }) => {
                    return Err(Self::fail_entry(
                        entry,
                        IpcError::UnauthorizedMessage(crate::ipc::MSG_FORM_SUBMISSION),
                    ));
                }
                Ok(RendererToBroker::ClipboardRequest { .. }) => {
                    return Err(Self::fail_entry(
                        entry,
                        IpcError::UnauthorizedMessage(crate::ipc::MSG_CLIPBOARD_REQUEST),
                    ));
                }
                Ok(
                    message @ (RendererToBroker::FetchRequest(_)
                    | RendererToBroker::FetchAbort { .. }),
                ) => {
                    if let Err(err) = accept_fetch_message(
                        &mut entry.fetch,
                        entry.document_epoch,
                        tab_id,
                        ctx,
                        message,
                    ) {
                        return Err(Self::fail_entry(entry, err));
                    }
                }
                Ok(RendererToBroker::StorageRequest(request)) => {
                    let response = match entry.storage.validate_and_handle(
                        tab_id,
                        ctx,
                        &mut self.storage,
                        &request,
                    ) {
                        Ok(response) => response,
                        Err(err) => return Err(Self::fail_entry(entry, err)),
                    };
                    let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
                        Ok(d) => d,
                        Err(err) => return Err(Self::fail_entry(entry, err)),
                    };
                    if let Err(err) = child.send_with_timeout(
                        &BrokerToRenderer::StorageResponse(Box::new(response)),
                        remaining,
                    ) {
                        return Err(Self::fail_entry(entry, err));
                    }
                }
                Ok(RendererToBroker::Error { code, message }) => {
                    return Err(format!("renderer error ({code}): {message}"));
                }
                Ok(_) => {
                    return Err(Self::fail_entry(entry, IpcError::UnknownMessageType(0)));
                }
                Err(err) => {
                    let exit_code = child.try_exit_code();
                    let diagnostic = match exit_code {
                        Some(code) => IpcError::BrokenPipe(format!(
                            "{err}; worker exited with code 0x{:08X}",
                            code as u32
                        )),
                        None => err,
                    };
                    return Err(Self::fail_entry(entry, diagnostic));
                }
            }
        }
    }

    /// Dispatch a stateful input event to an already initialized Renderer
    /// session, servicing any Broker-mediated resource requests before returning
    /// the next frame.
    pub fn dispatch_input_event(
        &mut self,
        tab_id: u64,
        ctx: &TabSecurityContext,
        mediator: Option<&BrokerResourceMediator>,
        event: RendererInputEvent,
        width: u32,
        height: u32,
        return_pixels: bool,
    ) -> Result<TabRenderOutcome, String> {
        match self.dispatch_input_event_with_action(
            tab_id,
            ctx,
            mediator,
            event,
            width,
            height,
            return_pixels,
        )? {
            TabInputOutcome::Rendered(outcome) => Ok(outcome),
            TabInputOutcome::NavigationRequested(_) => {
                Err("renderer requested top-level navigation; caller must handle it".into())
            }
            TabInputOutcome::FormSubmission(_) => {
                Err("renderer requested form submission; caller must handle it".into())
            }
        }
    }

    pub fn dispatch_input_event_with_action(
        &mut self,
        tab_id: u64,
        ctx: &TabSecurityContext,
        mediator: Option<&BrokerResourceMediator>,
        event: RendererInputEvent,
        width: u32,
        height: u32,
        return_pixels: bool,
    ) -> Result<TabInputOutcome, String> {
        self.dispatch_input_event_with_clipboard(
            tab_id,
            ctx,
            mediator,
            event,
            width,
            height,
            return_pixels,
            None,
        )
    }

    /// Dispatch an input event while retaining system clipboard ownership in
    /// the Broker. Requests must match the exact Ctrl+C/X/V key event in flight.
    pub fn dispatch_input_event_with_action_and_clipboard(
        &mut self,
        tab_id: u64,
        ctx: &TabSecurityContext,
        mediator: Option<&BrokerResourceMediator>,
        event: RendererInputEvent,
        width: u32,
        height: u32,
        return_pixels: bool,
        clipboard: &mut dyn ClipboardAccess,
    ) -> Result<TabInputOutcome, String> {
        self.dispatch_input_event_with_clipboard(
            tab_id,
            ctx,
            mediator,
            event,
            width,
            height,
            return_pixels,
            Some(clipboard),
        )
    }

    fn dispatch_input_event_with_clipboard(
        &mut self,
        tab_id: u64,
        ctx: &TabSecurityContext,
        mediator: Option<&BrokerResourceMediator>,
        event: RendererInputEvent,
        width: u32,
        height: u32,
        return_pixels: bool,
        mut clipboard: Option<&mut dyn ClipboardAccess>,
    ) -> Result<TabInputOutcome, String> {
        let _ = self.ensure_ready(tab_id)?;
        // A page may request top-level navigation only as the response to an
        // explicit user click. Other input types must never become a navigation
        // capability merely because a compromised Worker emits that message.
        // Tick is deliberately not a user gesture. Keep it outside every
        // navigation/submission authorization path even if the Worker is hostile.
        let is_tick = matches!(&event, RendererInputEvent::Tick);
        let navigation_allowed = !is_tick
            && matches!(
                &event,
                RendererInputEvent::ClickAt { .. }
                    | RendererInputEvent::PointerUp { button: 0, .. }
            );
        let submission_key_allowed = matches!(
            &event,
            RendererInputEvent::KeyDown {
                key,
                shift: false,
                ctrl: false,
                alt: false,
            } if key.eq_ignore_ascii_case("Enter") || key == " "
        );
        let submission_allowed = !is_tick
            && (matches!(
                &event,
                RendererInputEvent::ClickAt { .. }
                    | RendererInputEvent::PointerUp { button: 0, .. }
            ) || submission_key_allowed);
        let allowed_clipboard_operation = match &event {
            RendererInputEvent::KeyDown {
                key,
                shift: false,
                ctrl: true,
                alt: false,
            } if key.eq_ignore_ascii_case("c") => Some(ClipboardOperation::Copy),
            RendererInputEvent::KeyDown {
                key,
                shift: false,
                ctrl: true,
                alt: false,
            } if key.eq_ignore_ascii_case("x") => Some(ClipboardOperation::Cut),
            RendererInputEvent::KeyDown {
                key,
                shift: false,
                ctrl: true,
                alt: false,
            } if key.eq_ignore_ascii_case("v") => Some(ClipboardOperation::Paste),
            _ => None,
        };
        let mut clipboard_request_seen = false;
        // Mint a new unguessable capability for each eligible input dispatch;
        // it is never carried over to the next event.
        let dispatch_gesture_token = if navigation_allowed
            || submission_allowed
            || (allowed_clipboard_operation.is_some() && clipboard.is_some())
        {
            let mut token_bytes = [0u8; 16];
            getrandom::getrandom(&mut token_bytes)
                .ok()
                .map(|()| u128::from_le_bytes(token_bytes))
        } else {
            None
        };
        let turn_timeout = self.base_timeout;
        let turn_deadline = Instant::now() + turn_timeout;
        let entry = self.renderers.get_mut(&tab_id).unwrap();
        entry.storage.begin_turn();
        let pid = entry.child.as_ref().map(ConfinedChild::pid).unwrap_or(0);
        let child = entry.child.as_mut().expect("ready entry must have child");

        let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
            Ok(d) => d,
            Err(err) => return Err(Self::fail_entry(entry, err)),
        };
        if let Err(err) = child.send_with_timeout(
            &BrokerToRenderer::DispatchInput {
                tab_id,
                event,
                width,
                height,
                return_pixels,
                gesture_token: dispatch_gesture_token,
            },
            remaining,
        ) {
            return Err(Self::fail_entry(entry, err));
        }

        loop {
            let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
                Ok(d) => d,
                Err(err) => return Err(Self::fail_entry(entry, err)),
            };
            match child.recv_timeout(remaining) {
                Ok(RendererToBroker::RenderResult {
                    tab_id: got_tab,
                    width: rw,
                    height: rh,
                    non_white_pixels,
                    next_wakeup_ms,
                    sha256_hex,
                    rgba_pixels,
                }) => {
                    if got_tab != tab_id || rw != width || rh != height {
                        return Err(Self::fail_entry(
                            entry,
                            IpcError::UnauthorizedMessage(0x0013),
                        ));
                    }
                    return Ok(TabInputOutcome::Rendered(TabRenderOutcome {
                        tab_id,
                        worker_pid: pid,
                        width: rw,
                        height: rh,
                        non_white_pixels,
                        next_wakeup_ms,
                        sha256_hex,
                        rgba_pixels,
                    }));
                }
                Ok(RendererToBroker::NavigationRequest {
                    tab_id: got_tab,
                    gesture_token: got_token,
                    url,
                    referrerpolicy,
                    rel,
                }) => {
                    if !navigation_allowed
                        || Some(got_token) != dispatch_gesture_token
                        || got_tab != tab_id
                        || got_tab != ctx.tab_id
                    {
                        return Err(Self::fail_entry(
                            entry,
                            IpcError::UnauthorizedMessage(0x0016),
                        ));
                    }
                    let url = Url::parse(&url).map_err(|error| {
                        format!("Renderer returned invalid navigation URL: {error}")
                    })?;
                    return Ok(TabInputOutcome::NavigationRequested(
                        RendererNavigationRequest {
                            tab_id,
                            url,
                            referrerpolicy,
                            rel,
                        },
                    ));
                }
                Ok(RendererToBroker::FormSubmission {
                    tab_id: got_tab,
                    gesture_token: got_token,
                    method,
                    url,
                    entries,
                }) => {
                    if !submission_allowed
                        || Some(got_token) != dispatch_gesture_token
                        || got_tab != tab_id
                        || got_tab != ctx.tab_id
                    {
                        return Err(Self::fail_entry(
                            entry,
                            IpcError::UnauthorizedMessage(crate::ipc::MSG_FORM_SUBMISSION),
                        ));
                    }
                    let url = Url::parse(&url).map_err(|error| {
                        format!("Renderer returned invalid form action URL: {error}")
                    })?;
                    return Ok(TabInputOutcome::FormSubmission(crate::forms::Submission {
                        method,
                        url,
                        entries,
                    }));
                }
                Ok(RendererToBroker::ClipboardRequest {
                    tab_id: got_tab,
                    operation,
                    gesture_token: got_token,
                    text,
                }) => {
                    if clipboard_request_seen
                        || allowed_clipboard_operation != Some(operation)
                        || Some(got_token) != dispatch_gesture_token
                        || got_tab != tab_id
                        || got_tab != ctx.tab_id
                    {
                        return Err(Self::fail_entry(
                            entry,
                            IpcError::UnauthorizedMessage(crate::ipc::MSG_CLIPBOARD_REQUEST),
                        ));
                    }
                    clipboard_request_seen = true;
                    let (accepted, response_text) = match operation {
                        ClipboardOperation::Copy | ClipboardOperation::Cut => {
                            let accepted = text.as_deref().is_some_and(|value| {
                                value.len() <= MAX_IPC_CLIPBOARD_TEXT_BYTES
                                    && clipboard
                                        .as_deref_mut()
                                        .is_some_and(|access| access.set_text(value))
                            });
                            (accepted, None)
                        }
                        ClipboardOperation::Paste => {
                            let value = clipboard
                                .as_deref_mut()
                                .and_then(|access| access.get_text());
                            match value {
                                Some(value) if value.len() <= MAX_IPC_CLIPBOARD_TEXT_BYTES => {
                                    (true, Some(value))
                                }
                                _ => (false, None),
                            }
                        }
                    };
                    let response = BrokerToRenderer::ClipboardResponse {
                        tab_id,
                        operation,
                        gesture_token: got_token,
                        accepted,
                        text: response_text,
                    };
                    let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
                        Ok(d) => d,
                        Err(err) => return Err(Self::fail_entry(entry, err)),
                    };
                    if let Err(err) = child.send_with_timeout(&response, remaining) {
                        return Err(Self::fail_entry(entry, err));
                    }
                }
                Ok(req @ RendererToBroker::RequestSubresource { .. }) => {
                    let reply = match mediator {
                        Some(m) => m.handle_subresource_request(tab_id, ctx, &req),
                        None => BrokerToRenderer::SubresourceDenied {
                            request_id: 0,
                            reason: "no BrokerResourceMediator wired".into(),
                        },
                    };
                    let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
                        Ok(d) => d,
                        Err(err) => return Err(Self::fail_entry(entry, err)),
                    };
                    if let Err(err) = child.send_with_timeout(&reply, remaining) {
                        return Err(Self::fail_entry(entry, err));
                    }
                }
                Ok(
                    message @ (RendererToBroker::FetchRequest(_)
                    | RendererToBroker::FetchAbort { .. }),
                ) => {
                    if let Err(err) = accept_fetch_message(
                        &mut entry.fetch,
                        entry.document_epoch,
                        tab_id,
                        ctx,
                        message,
                    ) {
                        return Err(Self::fail_entry(entry, err));
                    }
                }
                Ok(RendererToBroker::StorageRequest(request)) => {
                    let response = match entry.storage.validate_and_handle(
                        tab_id,
                        ctx,
                        &mut self.storage,
                        &request,
                    ) {
                        Ok(response) => response,
                        Err(err) => return Err(Self::fail_entry(entry, err)),
                    };
                    let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
                        Ok(d) => d,
                        Err(err) => return Err(Self::fail_entry(entry, err)),
                    };
                    if let Err(err) = child.send_with_timeout(
                        &BrokerToRenderer::StorageResponse(Box::new(response)),
                        remaining,
                    ) {
                        return Err(Self::fail_entry(entry, err));
                    }
                }
                Ok(RendererToBroker::Error { code, message }) => {
                    return Err(format!("renderer error ({code}): {message}"));
                }
                Ok(_) => {
                    return Err(Self::fail_entry(entry, IpcError::UnknownMessageType(0)));
                }
                Err(err) => {
                    let exit_code = child.try_exit_code();
                    let diagnostic = match exit_code {
                        Some(code) => IpcError::BrokenPipe(format!(
                            "{err}; worker exited with code 0x{:08X}",
                            code as u32
                        )),
                        None => err,
                    };
                    return Err(Self::fail_entry(entry, diagnostic));
                }
            }
        }
    }

    /// Broker-mediated `fetch()` state of the tab's current Worker, so the
    /// Broker session that owns the committed document can run its requests.
    pub fn renderer_fetch_host_mut(&mut self, tab_id: u64) -> Option<&mut RendererFetchHost> {
        self.renderers
            .get_mut(&tab_id)
            .map(|entry| &mut entry.fetch)
    }

    pub fn renderer_fetch_host(&self, tab_id: u64) -> Option<&RendererFetchHost> {
        self.renderers.get(&tab_id).map(|entry| &entry.fetch)
    }

    /// True when at least one `fetch()` answer is waiting to be delivered.
    pub fn has_renderer_fetch_results(&self, tab_id: u64) -> bool {
        self.renderers
            .get(&tab_id)
            .is_some_and(|entry| entry.fetch.has_ready())
    }

    /// Deliver the oldest waiting `fetch()` answer to the tab's Worker as an
    /// ordinary network task and return the frame it renders afterwards.
    ///
    /// Like an event-loop Tick, a fetch answer is not a user gesture: no
    /// gesture token is minted and any navigation, form submission or
    /// clipboard request the Worker sends in response fails it closed.
    /// Returns `Ok(None)` when nothing is waiting.
    pub fn deliver_renderer_fetch_result(
        &mut self,
        tab_id: u64,
        ctx: &TabSecurityContext,
        mediator: Option<&BrokerResourceMediator>,
        width: u32,
        height: u32,
        return_pixels: bool,
    ) -> Result<Option<TabRenderOutcome>, String> {
        let _ = checked_rgba_len(width, height).map_err(|e| e.to_string())?;
        let turn_timeout = self.base_timeout;
        let turn_deadline = Instant::now() + turn_timeout;
        let Some(entry) = self.renderers.get_mut(&tab_id) else {
            return Ok(None);
        };
        if !matches!(entry.state, RendererLifecycleState::Ready) {
            return Ok(None);
        }
        let Some(result) = entry.fetch.take_ready() else {
            return Ok(None);
        };
        let pid = entry.child.as_ref().map(ConfinedChild::pid).unwrap_or(0);
        let message = match result.outcome {
            RendererFetchOutcome::Response {
                url,
                status,
                status_text,
                response_type,
                redirected,
                headers,
                body,
            } => BrokerToRenderer::FetchResponse(Box::new(IpcFetchResponse {
                tab_id,
                document_epoch: result.document_epoch,
                fetch_id: result.fetch_id,
                url,
                status,
                status_text,
                response_type,
                redirected,
                headers,
                body,
                width,
                height,
                return_pixels,
            })),
            RendererFetchOutcome::Error(message) => BrokerToRenderer::FetchError {
                tab_id,
                document_epoch: result.document_epoch,
                fetch_id: result.fetch_id,
                message,
                width,
                height,
                return_pixels,
            },
        };
        let Some(child) = entry.child.as_mut() else {
            return Ok(None);
        };
        entry.storage.begin_turn();
        let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
            Ok(d) => d,
            Err(err) => return Err(Self::fail_entry(entry, err)),
        };
        if let Err(err) = child.send_with_timeout(&message, remaining) {
            return Err(Self::fail_entry(entry, err));
        }
        loop {
            let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
                Ok(d) => d,
                Err(err) => return Err(Self::fail_entry(entry, err)),
            };
            match child.recv_timeout(remaining) {
                Ok(RendererToBroker::RenderResult {
                    tab_id: got_tab,
                    width: rw,
                    height: rh,
                    non_white_pixels,
                    next_wakeup_ms,
                    sha256_hex,
                    rgba_pixels,
                }) => {
                    if got_tab != tab_id || rw != width || rh != height {
                        return Err(Self::fail_entry(
                            entry,
                            IpcError::UnauthorizedMessage(0x0013),
                        ));
                    }
                    return Ok(Some(TabRenderOutcome {
                        tab_id,
                        worker_pid: pid,
                        width: rw,
                        height: rh,
                        non_white_pixels,
                        next_wakeup_ms,
                        sha256_hex,
                        rgba_pixels,
                    }));
                }
                Ok(req @ RendererToBroker::RequestSubresource { .. }) => {
                    let reply = match mediator {
                        Some(m) => m.handle_subresource_request(tab_id, ctx, &req),
                        None => BrokerToRenderer::SubresourceDenied {
                            request_id: 0,
                            reason: "no BrokerResourceMediator wired".into(),
                        },
                    };
                    let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
                        Ok(d) => d,
                        Err(err) => return Err(Self::fail_entry(entry, err)),
                    };
                    if let Err(err) = child.send_with_timeout(&reply, remaining) {
                        return Err(Self::fail_entry(entry, err));
                    }
                }
                Ok(
                    message @ (RendererToBroker::FetchRequest(_)
                    | RendererToBroker::FetchAbort { .. }),
                ) => {
                    if let Err(err) = accept_fetch_message(
                        &mut entry.fetch,
                        entry.document_epoch,
                        tab_id,
                        ctx,
                        message,
                    ) {
                        return Err(Self::fail_entry(entry, err));
                    }
                }
                Ok(RendererToBroker::StorageRequest(request)) => {
                    let response = match entry.storage.validate_and_handle(
                        tab_id,
                        ctx,
                        &mut self.storage,
                        &request,
                    ) {
                        Ok(response) => response,
                        Err(err) => return Err(Self::fail_entry(entry, err)),
                    };
                    let remaining = match remaining_turn_budget(turn_deadline, turn_timeout) {
                        Ok(d) => d,
                        Err(err) => return Err(Self::fail_entry(entry, err)),
                    };
                    if let Err(err) = child.send_with_timeout(
                        &BrokerToRenderer::StorageResponse(Box::new(response)),
                        remaining,
                    ) {
                        return Err(Self::fail_entry(entry, err));
                    }
                }
                Ok(RendererToBroker::NavigationRequest { .. }) => {
                    return Err(Self::fail_entry(
                        entry,
                        IpcError::UnauthorizedMessage(crate::ipc::MSG_NAVIGATION_REQUEST),
                    ));
                }
                Ok(RendererToBroker::FormSubmission { .. }) => {
                    return Err(Self::fail_entry(
                        entry,
                        IpcError::UnauthorizedMessage(crate::ipc::MSG_FORM_SUBMISSION),
                    ));
                }
                Ok(RendererToBroker::ClipboardRequest { .. }) => {
                    return Err(Self::fail_entry(
                        entry,
                        IpcError::UnauthorizedMessage(crate::ipc::MSG_CLIPBOARD_REQUEST),
                    ));
                }
                Ok(RendererToBroker::Error { code, message }) => {
                    return Err(format!("renderer error ({code}): {message}"));
                }
                Ok(_) => {
                    return Err(Self::fail_entry(entry, IpcError::UnknownMessageType(0)));
                }
                Err(err) => {
                    let exit_code = child.try_exit_code();
                    let diagnostic = match exit_code {
                        Some(code) => IpcError::BrokenPipe(format!(
                            "{err}; worker exited with code 0x{:08X}",
                            code as u32
                        )),
                        None => err,
                    };
                    return Err(Self::fail_entry(entry, diagnostic));
                }
            }
        }
    }

    /// Explicitly recover a crashed or timed-out tab by discarding its dead
    /// handle and spawning a fresh confined Renderer without disturbing siblings.
    pub fn recover_tab(&mut self, tab_id: u64) -> Result<&ConfinementReport, String> {
        if let Some(mut old) = self.renderers.remove(&tab_id) {
            old.state = RendererLifecycleState::Respawning;
            if let Some(mut c) = old.child.take() {
                c.terminate_now();
            }
        }
        self.ensure_ready(tab_id)
    }

    /// Cleanly shut down and remove one tab's confined Renderer and clear its
    /// `sessionStorage` partitions.
    pub fn close_tab(&mut self, tab_id: u64) {
        self.storage.clear_tab_session_storage(tab_id);
        if let Some(mut entry) = self.renderers.remove(&tab_id) {
            entry.state = RendererLifecycleState::Closed;
            if let Some(mut child) = entry.child.take() {
                let _ = child
                    .send_with_timeout(&BrokerToRenderer::Shutdown, Duration::from_millis(250));
                let _ = child.recv_timeout(Duration::from_millis(250));
                child.terminate_now();
            }
        }
    }

    /// Borrow mutable handle to raw child (strictly for integration/adversarial tests).
    #[doc(hidden)]
    pub fn child_mut_for_test(&mut self, tab_id: u64) -> Option<&mut ConfinedChild> {
        self.renderers
            .get_mut(&tab_id)
            .and_then(|r| r.child.as_mut())
    }

    /// Mark a tab Crashed cleanly when a test forces termination on raw child handle.
    #[doc(hidden)]
    pub fn record_fault_for_test(&mut self, tab_id: u64, err: IpcError) -> String {
        if let Some(entry) = self.renderers.get_mut(&tab_id) {
            Self::fail_entry(entry, err)
        } else {
            format!("no renderer for tab {tab_id}")
        }
    }

    fn fail_entry(entry: &mut ManagedTabRenderer, err: IpcError) -> String {
        let msg = err.to_string();
        entry.state = match err {
            IpcError::TimedOut(_) => RendererLifecycleState::TimedOut,
            _ => RendererLifecycleState::Crashed {
                reason: msg.clone(),
            },
        };
        if let Some(mut c) = entry.child.take() {
            c.terminate_now();
        }
        format!("tab {} renderer faulted: {msg}", entry.tab_id)
    }
}

fn remaining_turn_budget(deadline: Instant, total: Duration) -> Result<Duration, IpcError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(IpcError::TimedOut(total));
    }
    Ok(deadline.saturating_duration_since(now))
}

impl Drop for TabRendererPool {
    fn drop(&mut self) {
        let ids: Vec<u64> = self.renderers.keys().copied().collect();
        for id in ids {
            self.close_tab(id);
        }
    }
}

/// Convert painted ARGB (`0x00RRGGBB` / `Canvas::to_u32_buffer`) into tight RGBA bytes.
pub fn u32_pixels_to_rgba(pixels: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.len() * 4);
    for &px in pixels {
        let r = ((px >> 16) & 0xFF) as u8;
        let g = ((px >> 8) & 0xFF) as u8;
        let b = (px & 0xFF) as u8;
        let a = ((px >> 24) & 0xFF) as u8;
        out.extend_from_slice(&[r, g, b, a]);
    }
    out
}

/// Convert tight RGBA bytes back into `minifb`-compatible `0x00RRGGBB` u32 buffer.
pub fn rgba_to_u32_pixels(rgba: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(rgba.len() / 4);
    for px in rgba.chunks_exact(4) {
        let word = ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | (px[2] as u32);
        out.push(word);
    }
    out
}

#[allow(dead_code)]
fn _path_check(_: &Path) {}
