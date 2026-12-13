mod account;
mod auth;
mod neutralization;
mod policy;
mod request;
mod schema;
mod thinking;
mod tool_history;
mod url;

pub use account::{
    antigravity_account_observation_due, antigravity_account_observation_update,
    antigravity_entitlement_candidates, antigravity_quota_info_remaining_fraction,
    build_antigravity_fetch_available_models_body, is_antigravity_entitlement_rejection,
    parse_antigravity_code_assist_response, retain_antigravity_model_quota,
    AntigravityCodeAssistInfo,
};
pub use auth::{
    antigravity_client_identity, build_antigravity_static_client_headers,
    build_antigravity_static_identity_headers, resolve_antigravity_account_client_identity,
    resolve_antigravity_account_identity_headers, resolve_antigravity_identity_fields,
    resolve_local_antigravity_request_auth, AntigravityRequestAuth, AntigravityRequestAuthSupport,
    AntigravityRequestAuthUnsupportedReason, ANTIGRAVITY_PROVIDER_TYPE,
};
pub use neutralization::apply_antigravity_identity_neutralization;
pub use policy::{
    classify_local_antigravity_request_support, is_antigravity_provider_transport,
    AntigravityRequestSideSpec, AntigravityRequestSideSupport,
    AntigravityRequestSideUnsupportedReason,
};
pub use request::{
    build_antigravity_safe_v1internal_request, classify_antigravity_safe_request_body,
    classify_antigravity_thought_signature_rejection, is_antigravity_corrupted_thought_signature,
    repair_antigravity_thought_signature_rejection, repair_antigravity_thought_signatures,
    AntigravityEnvelopeRequestType, AntigravityRequestEnvelopeSupport,
    AntigravityRequestEnvelopeUnsupportedReason, AntigravityThoughtSignatureRejection,
};
pub use thinking::{
    antigravity_model_supports_thinking_variants, antigravity_model_thinking_variant,
    antigravity_request_thinking_level, AntigravityThinkingLevel,
};
pub use url::{
    build_antigravity_v1internal_url, AntigravityRequestUrlAction,
    ANTIGRAVITY_V1INTERNAL_PATH_TEMPLATE,
};
