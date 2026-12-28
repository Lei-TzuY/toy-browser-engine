//! browser_engine — A minimal browser engine built from scratch in Rust.
//!
//! Pipeline:
//!  HTML string
//!   → `html::parse_html`      → DOM tree  (`dom::Node`)
//!   → `style::style_tree`     → Styled tree (`style::StyledNode`)
//!   → `layout::layout_tree`   → Layout tree (`layout::LayoutBox`)
//!   → `paint::paint`          → Pixel canvas (`paint::Canvas`) → PPM file

pub mod animation;
pub mod async_nav;
pub mod audio;
pub mod broker;
pub mod broker_fetch;
#[path = "browser_cookie_session_final.rs"]
pub mod browser;
#[allow(dead_code)]
#[path = "browser.rs"]
mod browser_prev;
pub mod canvas;
pub mod cookie;
pub mod cookie_network;
pub mod cookie_same_site;
pub mod cors_settings;
pub mod cross_origin_embedder_policy;
pub mod cross_origin_resource_policy;
pub mod css;
pub mod document;
pub mod document_policy_container;
pub mod document_referrer;
pub mod dom;
pub mod editing;
pub mod eventloop;
pub mod fetch_cache_mode;
pub(crate) mod fetch_cors;
pub(crate) mod fetch_cors_preflight;
pub(crate) mod fetch_cors_redirect;
pub(crate) mod fetch_integrity;
pub mod fetch_metadata;
pub mod fetch_redirect_mode;
pub mod fetch_redirect_policy;
pub mod form_state;
pub mod forms;
pub mod hsts;
pub mod hsts_network;
pub mod html;
pub mod html_subresource_integrity;
pub mod http_cache_age;
pub mod http_cache_policy;
pub mod http_cache_revalidation;
pub mod http_cache_vary;
pub(crate) mod http_structured_field;
pub mod hyperlink_referrer;
pub mod image;
pub mod input;
pub mod integrity_policy;
pub mod integrity_policy_headers;
pub mod integrity_policy_reporting;
pub mod integrity_report_queue;
pub mod ipc;
pub mod layout;
#[path = "navigation_network_with_credentials.rs"]
pub mod navigation_network;
pub mod net;
pub mod paint;
pub mod redirect_policy;
pub mod referrer_meta;
pub mod referrer_policy;
pub mod renderer_worker;
pub mod reporting_coordinator;
pub mod reporting_delivery;
pub mod reporting_endpoint_state;
pub mod reporting_endpoints;
pub mod reporting_request;
pub mod reporting_retry;
pub mod reporting_runtime;
pub mod reporting_scheduler;
pub mod sandbox;
pub mod script;
pub mod select_state;
pub mod session_network;
mod session_redirect;
pub mod style;
pub mod stylesheet_mime;
pub mod subresource_cors;
pub mod subresource_cors_credentials;
pub mod subresource_integrity_policy;
pub mod subresource_referrer;
pub mod svg;
pub mod text;
pub mod transition;
pub mod validation;

pub use animation::AnimationManager;
pub use browser::Browser;
pub use cookie_network::{CookieJarRef, CookieNetwork};
pub use cookie_same_site::{cookie_allows_request, same_site_allows, SameSiteRequestContext};
pub use cors_settings::{
    cors_enabled, parse_cors_settings_attribute, CorsCredentialsMode, CorsSettingsAttribute,
};
pub use cross_origin_embedder_policy::{
    parse_cross_origin_embedder_policy, parse_cross_origin_embedder_policy_report_only,
    ParsedCrossOriginEmbedderPolicy,
};
pub use cross_origin_resource_policy::{
    cross_origin_resource_policy_allows, cross_origin_resource_policy_internal_check,
    parse_cross_origin_resource_policy, response_allows_cross_origin_resource,
    response_allows_cross_origin_resource_with_embedder_policy, CorpOriginRelation,
    CrossOriginEmbedderPolicy, CrossOriginResourcePolicy,
};
pub use document::{Document, PointerState};
pub use document_policy_container::{DocumentPolicyContainer, NoCorsResponsePolicyResult};
pub use document_referrer::DocumentReferrerContext;
pub use fetch_cache_mode::{
    cache_mode_is_valid_for_request_mode, effective_cache_mode_for_headers, FetchCacheMode,
};
pub use fetch_metadata::{
    apply_fetch_metadata_headers, classify_fetch_metadata_site, FetchMetadataDestination,
    FetchMetadataMode, FetchMetadataSite,
};
pub use fetch_redirect_mode::{
    is_fetch_redirect_status, no_cors_redirect_mode_is_valid, redirect_response_disposition,
    RedirectResponseDisposition,
};
pub use fetch_redirect_policy::FetchRedirectMode;
pub use hsts::{HstsCache, HstsPolicy};
pub use hsts_network::{HstsCacheRef, HstsNetwork};
pub use html::extract_inline_styles;
pub use html_subresource_integrity::{
    fetch_html_subresource_with_integrity, fetch_html_subresource_with_integrity_reporting,
    HtmlSubresourceIntegrityError, HtmlSubresourceIntegrityResult,
};
pub use http_cache_age::{
    corrected_initial_age_secs, current_age_secs, response_age_value_secs, HttpCacheAgeInput,
};
pub use http_cache_policy::{
    cached_response_is_fresh, response_cache_policy, HttpResponseCachePolicy,
};
pub use http_cache_revalidation::{
    cache_revalidation_headers, response_cache_validators, response_confirms_not_modified,
    HttpCacheValidators,
};
pub use http_cache_vary::{parse_vary, vary_matches, HttpVary};
pub use hyperlink_referrer::{
    hyperlink_referrer_policy, parse_referrer_policy_attribute, rel_has_noreferrer,
};
pub use integrity_policy::{
    evaluate_integrity_policy, IntegrityPolicy, IntegrityPolicyDecision,
    IntegrityPolicyDestination, IntegrityPolicyRequestMode, IntegrityPolicySource,
};
pub use integrity_policy_headers::{
    IntegrityPolicyContainer, INTEGRITY_POLICY_HEADER, INTEGRITY_POLICY_REPORT_ONLY_HEADER,
};
pub use integrity_policy_reporting::{
    build_coep_violation_reports, build_integrity_violation_reports, IntegrityViolationReport,
    IntegrityViolationReportBody, COEP_VIOLATION_REPORT_TYPE, INTEGRITY_VIOLATION_REPORT_TYPE,
};
pub use integrity_report_queue::IntegrityReportQueue;
pub use navigation_network::NavigationNetwork;
pub use net::{MemoryLoader, ResourceLoader, Url};
pub use redirect_policy::{RedirectError, RedirectPlanner, FETCH_MAX_REDIRECTS};
pub use referrer_meta::apply_meta_referrer_policies;
pub use referrer_policy::{RedirectReferrerState, ReferrerPolicy};
pub use reporting_coordinator::ReportingCoordinator;
pub use reporting_delivery::{
    batch_resolved_integrity_reports, ReportingDeliveryBatch, REPORTING_CONTENT_TYPE,
};
pub use reporting_endpoint_state::ReportingEndpointState;
pub use reporting_endpoints::{
    resolve_integrity_violation_reports, ReportingEndpoint, ReportingEndpoints,
    ResolvedIntegrityViolationReport, REPORTING_ENDPOINTS_HEADER,
};
pub use reporting_request::{
    build_reporting_delivery_request, build_reporting_delivery_requests,
    reporting_delivery_succeeded,
};
pub use reporting_retry::{
    ReportingRetryDecision, ReportingRetryEntry, ReportingRetryPolicy, ReportingRetryQueue,
    DEFAULT_REPORTING_MAX_ATTEMPTS, DEFAULT_REPORTING_RETRY_INITIAL_DELAY_MS,
    DEFAULT_REPORTING_RETRY_MAX_DELAY_MS, MAX_REPORTING_RETRY_REPORTS,
};
pub use reporting_runtime::{ReportingDeliveryRuntime, ReportingRuntimeCompletion};
pub use reporting_scheduler::{
    ReportingDeliveryDisposition, ReportingDeliveryFailure, ReportingDeliveryOutcome,
    ReportingDeliveryScheduler, MAX_IN_FLIGHT_REPORTING_DELIVERIES,
};
pub use session_network::SessionNetwork;
pub use stylesheet_mime::{
    stylesheet_mime_disposition, stylesheet_response_is_css, StylesheetMimeDisposition,
};
pub use subresource_cors::validate_subresource_cors_response;
pub use subresource_integrity_policy::{
    enforce_subresource_integrity, evaluate_subresource_integrity_policy,
    integrity_metadata_has_supported_expression, SubresourceIntegrityError,
    SubresourceIntegrityResult,
};
pub use subresource_referrer::{
    prepare_subresource_request, subresource_redirect_state, subresource_referrer_policy,
};
pub use transition::TransitionManager;
