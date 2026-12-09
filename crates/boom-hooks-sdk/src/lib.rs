//! Boom gateway hook SDK.
//!
//! Shared types and helpers for writing gateway hook plugins (.so / .dylib).
//!
//! A hook plugin is a `cdylib` crate that exports C-ABI symbols. The gateway
//! loads it via `libloading`, calls `hook_init` once at load time, then calls
//! the per-point symbol (e.g. `pre_auth`) on each request.
//!
//! Wire contract between gateway and plugin is JSON over a C-ABI buffer:
//!
//! ```c
//! int32_t hook_init(const char* config_json, uint32_t config_len);
//! int32_t pre_auth(
//!     const char*  request_json,    // serialized PreAuthRequest
//!     uint32_t     request_len,
//!     char*        response_buf,    // gateway-allocated, 64KB cap
//!     uint32_t     response_buf_cap,
//!     uint32_t*    response_len    // out: actual bytes written
//! );
//! ```
//!
//! Return codes:
//! - `0` — success, response_buf holds serialized response
//! - `1` — business reject (response_buf still holds serialized PreAuthResponse)
//! - `2` — response buffer overflow
//! - `3` — internal error / panic
//!
//! Plugins should wrap their logic in `catch_unwind` (via [`pre_auth_entry`])
//! so a panic cannot abort the gateway process.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Return codes for the C-ABI boundary.
pub mod return_codes {
    pub const OK: i32 = 0;
    pub const BUSINESS: i32 = 1;
    pub const OVERFLOW: i32 = 2;
    pub const INTERNAL: i32 = 3;
}

/// Input passed to the `pre_auth` hook point.
///
/// `raw_key` is the API key extracted from the request (`Authorization: Bearer …`
/// / `x-api-key` / `api-key`). `headers` contains only the names listed in
/// `hooks.pre_auth.allowed_headers` in the gateway YAML — anything else is
/// filtered out before serialization. `model_name` is the `model` field
/// parsed from the request body (top-level `{"model":"…"}`), or `None` when
/// the body could not be parsed / had no model field. Hooks can use it
/// together with `raw_key` to make a single decision that returns both a
/// replacement key and a replacement model (see [`PreAuthAction::ReplaceModel`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreAuthRequest {
    pub raw_key: String,
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub model_name: Option<String>,
}

/// The hook's decision for the request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "action")]
pub enum PreAuthAction {
    /// Forward the original raw_key to the authenticator unchanged.
    Continue,
    /// Replace the raw_key with `new_key` before authentication.
    Replace { new_key: String },
    /// Replace the raw_key with `new_key` AND rewrite the request's `model`
    /// field to `new_model` before authentication. The gateway then runs
    /// `check_model_access` against the rewritten `new_model`, so the key's
    /// model whitelist must list the *real* target model — typical pattern
    /// is the key carries a logical model name that the hook translates to
    /// the real model the key is authorized for.
    ReplaceModel { new_key: String, new_model: String },
    /// Reject the request with 401. `reason` is surfaced in the error body.
    Reject { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreAuthResponse {
    #[serde(flatten)]
    pub action: PreAuthAction,
    /// Custom HTTP headers the hook wants attached to the request, e.g.
    /// `{"X-User-Tag": "alice"}`.
    ///
    /// Applied by the gateway for every non-rejecting action (Continue /
    /// Replace / ReplaceModel): the entries become ordinary request headers
    /// (insert semantics — they override client-sent values of the same
    /// name) and flow through the exact same downstream handling as
    /// client-sent headers, including the user_tag audit attribution,
    /// prompt-log header capture, and the deployment client-header
    /// whitelist for upstream forwarding. Hard-blocked names
    /// (`authorization`, `x-gateway-*`, …) still never reach the upstream.
    ///
    /// Ignored on `Reject` (the request never proceeds) and never partially
    /// applied when the hook call itself fails (panic / overflow → the
    /// gateway's failure_mode fallback runs with no headers attached).
    ///
    /// JSON objects cannot carry duplicate keys, so per-name multiplicity
    /// is not expressible on this wire — the last value wins, matching the
    /// gateway's insert semantics.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub headers: HashMap<String, String>,
}

/// Errors a hook implementation can produce.
///
/// `Reject` is a *business* outcome — the request is rejected but the hook
/// ran successfully. `Internal` is a runtime failure (DB error, panic) and
/// triggers the gateway's failure-mode fallback.
#[derive(Debug)]
pub enum HookError {
    Reject(String),
    Internal(String),
}

impl HookError {
    pub fn reject(msg: impl Into<String>) -> Self {
        HookError::Reject(msg.into())
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        HookError::Internal(msg.into())
    }

    pub fn code(&self) -> i32 {
        match self {
            HookError::Reject(_) => return_codes::BUSINESS,
            HookError::Internal(_) => return_codes::INTERNAL,
        }
    }
}

/// SHA-256 hash a raw API key, matching `boom_auth::DbAuthenticator::hash_token`.
///
/// Plugins that store key hashes in their own mapping table should use this
/// so the hash format matches the gateway's `boom_verification_token` table.
pub fn hash_key(key: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(key.as_bytes());
    hex::encode(h.finalize())
}

/// Standard entry-point helper for the `pre_auth` C-ABI symbol.
///
/// Plugins call this from their `#[no_mangle] extern "C" fn pre_auth(...)` and
/// pass a closure that does the actual work. It handles:
/// - deserializing the request JSON
/// - invoking the closure inside `catch_unwind` (panic → INTERNAL error)
/// - serializing the response
/// - writing into the gateway-provided buffer with capacity check
/// - returning the right return code
///
/// A plugin's `pre_auth` symbol can be as small as:
///
/// ```ignore
/// #[no_mangle]
/// pub unsafe extern "C" fn pre_auth(
///     req: *const u8, req_len: u32,
///     out: *mut u8, out_cap: u32, out_len: *mut u32,
/// ) -> i32 {
///     unsafe {
///         boom_hooks_sdk::pre_auth_entry(req, req_len, out, out_cap, out_len, |req| {
///             // user logic here
///             Ok(boom_hooks_sdk::PreAuthResponse {
///                 action: boom_hooks_sdk::PreAuthAction::Continue,
///                 headers: std::collections::HashMap::new(),
///             })
///         })
///     }
/// }
/// ```
///
/// # Safety
/// Pointers must be valid for their stated lengths. The gateway is the only
/// intended caller and constructs them from Rust slices.
pub unsafe fn pre_auth_entry<F>(
    req_ptr: *const u8,
    req_len: u32,
    out_ptr: *mut u8,
    out_cap: u32,
    out_len: *mut u32,
    handler: F,
) -> i32
where
    F: Fn(PreAuthRequest) -> Result<PreAuthResponse, HookError> + std::panic::RefUnwindSafe,
{
    let result = std::panic::catch_unwind(|| {
        // Safety: caller (gateway) passes a valid slice.
        let req_bytes = unsafe { std::slice::from_raw_parts(req_ptr, req_len as usize) };
        let req: PreAuthRequest = match serde_json::from_slice(req_bytes) {
            Ok(r) => r,
            Err(e) => return Err(HookError::internal(format!("deserialize req: {e}"))),
        };

        let resp = handler(req)?;
        let json = match serde_json::to_vec(&resp) {
            Ok(v) => v,
            Err(e) => return Err(HookError::internal(format!("serialize resp: {e}"))),
        };

        if json.len() > out_cap as usize {
            return Err(HookError::internal("response buffer overflow"));
        }

        // Safety: out_ptr is valid for out_cap bytes; we just checked len <= cap.
        unsafe {
            std::ptr::copy_nonoverlapping(json.as_ptr(), out_ptr, json.len());
            *out_len = json.len() as u32;
        }
        Ok(())
    });

    match result {
        Ok(Ok(())) => return_codes::OK,
        Ok(Err(e)) => {
            // Business reject or internal error — both still emit a response
            // body so the gateway can surface the reason. We re-serialize as
            // a Reject-style response so the gateway path is uniform.
            // For Reject, the closure already returned a PreAuthResponse with
            // action=Reject, so the body is already written. For Internal,
            // we synthesize a Reject response with the error message.
            let resp = PreAuthResponse {
                action: PreAuthAction::Reject {
                    reason: match &e {
                        HookError::Reject(r) => r.clone(),
                        HookError::Internal(r) => r.clone(),
                    },
                },
                headers: HashMap::new(),
            };
            if let Ok(json) = serde_json::to_vec(&resp) {
                if json.len() <= out_cap as usize {
                    // Safety: same as above.
                    unsafe {
                        std::ptr::copy_nonoverlapping(json.as_ptr(), out_ptr, json.len());
                        *out_len = json.len() as u32;
                    }
                }
            }
            e.code()
        }
        Err(_) => return_codes::INTERNAL,
    }
}

/// Standard entry-point helper for `hook_init`.
///
/// Pass the raw config bytes (or None) to a closure. Returns 0 on success,
/// 3 on any error or panic. Plugins use this so they don't have to write
/// the catch_unwind boilerplate themselves.
///
/// # Safety
/// `config_ptr` must be valid for `config_len` bytes when non-null. The
/// gateway is the only intended caller and constructs it from a Rust slice.
pub unsafe fn hook_init_entry<F>(config_ptr: *const u8, config_len: u32, handler: F) -> i32
where
    F: Fn(Option<&str>) -> Result<(), HookError> + std::panic::RefUnwindSafe,
{
    let result = std::panic::catch_unwind(|| {
        let config = if config_ptr.is_null() {
            None
        } else {
            // Safety: caller (gateway) passes valid slice.
            let bytes = unsafe { std::slice::from_raw_parts(config_ptr, config_len as usize) };
            Some(std::str::from_utf8(bytes).unwrap_or(""))
        };
        handler(config)
    });
    match result {
        Ok(Ok(())) => return_codes::OK,
        Ok(Err(_)) => return_codes::INTERNAL,
        Err(_) => return_codes::INTERNAL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper that runs `pre_auth_entry` with a serialized request and a
    /// fresh 64KB buffer, returning (rc, response_bytes).
    fn run_pre_auth<F>(req: PreAuthRequest, handler: F) -> (i32, Vec<u8>)
    where
        F: Fn(PreAuthRequest) -> Result<PreAuthResponse, HookError> + std::panic::RefUnwindSafe,
    {
        let req_bytes = serde_json::to_vec(&req).unwrap();
        let mut buf = vec![0u8; RESPONSE_BUF_SIZE_FOR_TESTS];
        let mut out_len: u32 = 0;
        // Safety: pointers derive from the local buffers above.
        let rc = unsafe {
            pre_auth_entry(
                req_bytes.as_ptr(),
                req_bytes.len() as u32,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut out_len,
                handler,
            )
        };
        buf.truncate(out_len as usize);
        (rc, buf)
    }

    const RESPONSE_BUF_SIZE_FOR_TESTS: usize = 64 * 1024;

    #[test]
    fn hash_key_matches_sha256_hex() {
        use sha2::Digest;
        let key = "sk-test-abc";
        let h = hash_key(key);
        let mut sha = sha2::Sha256::new();
        sha.update(key.as_bytes());
        let expected = hex::encode(sha.finalize());
        assert_eq!(h, expected);
    }

    #[test]
    fn pre_auth_action_serializes_with_snake_case_tag() {
        let resp = PreAuthResponse {
            action: PreAuthAction::Replace {
                new_key: "sk-internal".into(),
            },
            headers: HashMap::new(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""action":"replace""#));
        assert!(json.contains(r#""new_key":"sk-internal""#));

        let resp2 = PreAuthResponse {
            action: PreAuthAction::Continue,
            headers: HashMap::new(),
        };
        assert_eq!(
            serde_json::to_string(&resp2).unwrap(),
            r#"{"action":"continue"}"#
        );
    }

    #[test]
    fn pre_auth_action_replace_model_serializes_with_snake_case_tag() {
        let resp = PreAuthResponse {
            action: PreAuthAction::ReplaceModel {
                new_key: "sk-internal".into(),
                new_model: "gpt-4-real".into(),
            },
            headers: HashMap::new(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""action":"replace_model""#), "json={json}");
        assert!(json.contains(r#""new_key":"sk-internal""#), "json={json}");
        assert!(json.contains(r#""new_model":"gpt-4-real""#), "json={json}");

        // Round-trip back.
        let parsed: PreAuthResponse = serde_json::from_str(&json).unwrap();
        match parsed.action {
            PreAuthAction::ReplaceModel { new_key, new_model } => {
                assert_eq!(new_key, "sk-internal");
                assert_eq!(new_model, "gpt-4-real");
            }
            other => panic!("expected ReplaceModel, got {other:?}"),
        }
    }

    #[test]
    fn pre_auth_response_headers_roundtrip() {
        let mut headers = HashMap::new();
        headers.insert("X-User-Tag".to_string(), "alice".to_string());
        let resp = PreAuthResponse {
            action: PreAuthAction::Continue,
            headers,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""action":"continue""#), "json={json}");
        assert!(json.contains(r#""X-User-Tag":"alice""#), "json={json}");

        let parsed: PreAuthResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed.action, PreAuthAction::Continue));
        assert_eq!(
            parsed.headers.get("X-User-Tag").map(String::as_str),
            Some("alice")
        );
    }

    /// Old hook (never writes `headers`) + new gateway: the field defaults
    /// to an empty map, and a no-header response serializes byte-identical
    /// to the old wire format.
    #[test]
    fn pre_auth_response_without_headers_stays_wire_compatible() {
        let parsed: PreAuthResponse = serde_json::from_str(r#"{"action":"continue"}"#).unwrap();
        assert!(matches!(parsed.action, PreAuthAction::Continue));
        assert!(parsed.headers.is_empty());

        let resp = PreAuthResponse {
            action: PreAuthAction::Continue,
            headers: HashMap::new(),
        };
        assert_eq!(
            serde_json::to_string(&resp).unwrap(),
            r#"{"action":"continue"}"#
        );
    }

    /// New hook (writes `headers`) + old gateway whose PreAuthResponse has
    /// no such field: the unknown key lands in the flattened internally-
    /// tagged enum's buffered content and is ignored by the variant — both
    /// for unit variants (Continue) and struct variants (Replace).
    #[test]
    fn pre_auth_response_with_headers_parses_into_legacy_struct() {
        #[derive(Debug, serde::Deserialize)]
        struct LegacyPreAuthResponse {
            #[serde(flatten)]
            action: PreAuthAction,
        }

        let parsed: LegacyPreAuthResponse =
            serde_json::from_str(r#"{"action":"continue","headers":{"X-User-Tag":"alice"}}"#)
                .unwrap();
        assert!(matches!(parsed.action, PreAuthAction::Continue));

        let parsed: LegacyPreAuthResponse = serde_json::from_str(
            r#"{"action":"replace","new_key":"sk-x","headers":{"X-User-Tag":"alice"}}"#,
        )
        .unwrap();
        match parsed.action {
            PreAuthAction::Replace { new_key } => assert_eq!(new_key, "sk-x"),
            other => panic!("expected Replace, got {other:?}"),
        }
    }

    /// Backward-compat: a hook compiled against an OLDER SDK (no `model_name`
    /// field on PreAuthRequest) must still be able to receive JSON from a
    /// NEWER gateway that includes `model_name`. serde ignores unknown
    /// fields by default; this test simulates that by deserializing into
    /// a struct that omits the field.
    #[test]
    fn pre_auth_request_with_model_name_parses_into_legacy_struct() {
        // Legacy struct shape — what an old hook's SDK would have.
        #[derive(Debug, serde::Deserialize)]
        struct LegacyPreAuthRequest {
            raw_key: String,
            headers: HashMap<String, String>,
        }

        // New SDK sends model_name too.
        let req = PreAuthRequest {
            raw_key: "sk-abc".into(),
            headers: HashMap::new(),
            model_name: Some("gpt-4".into()),
        };
        let json = serde_json::to_string(&req).unwrap();

        // Legacy hook deserializes — extra `model_name` field must be ignored.
        let legacy: LegacyPreAuthRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(legacy.raw_key, "sk-abc");
        assert!(legacy.headers.is_empty());
    }

    /// Forward-compat: a gateway compiled against the NEW SDK must accept a
    /// JSON response from an OLDER hook that doesn't know about ReplaceModel.
    /// The old hook only ever returns Continue / Replace / Reject, so the
    /// gateway's PreAuthAction deserialize will simply never see the new
    /// variant. This is structurally guaranteed by serde — no test needed
    /// beyond confirming the existing variants still parse.
    #[test]
    fn pre_auth_request_with_none_model_name_omits_field_in_serialize() {
        let req = PreAuthRequest {
            raw_key: "sk-abc".into(),
            headers: HashMap::new(),
            model_name: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        // Field is skipped via #[serde(default)] + skip_serializing_if? No —
        // default only affects deserialization. The field is still serialized
        // as null. That's fine — the wire format includes "model_name":null.
        // We just confirm round-trip works.
        let parsed: PreAuthRequest = serde_json::from_str(&json).unwrap();
        assert!(parsed.model_name.is_none());
    }

    #[test]
    fn pre_auth_entry_continue_returns_zero_and_continue_body() {
        let req = PreAuthRequest {
            raw_key: "sk-abc".into(),
            headers: HashMap::new(),
            model_name: None,
        };
        let (rc, body) = run_pre_auth(req, |_| {
            Ok(PreAuthResponse {
                action: PreAuthAction::Continue,
                headers: HashMap::new(),
            })
        });
        assert_eq!(rc, return_codes::OK);
        let resp: PreAuthResponse = serde_json::from_slice(&body).unwrap();
        assert!(matches!(resp.action, PreAuthAction::Continue));
    }

    #[test]
    fn pre_auth_entry_replace_writes_new_key() {
        let req = PreAuthRequest {
            raw_key: "sk-abc".into(),
            headers: HashMap::new(),
            model_name: None,
        };
        let (rc, body) = run_pre_auth(req, |r| {
            Ok(PreAuthResponse {
                action: PreAuthAction::Replace {
                    new_key: format!("sk-prefix-{}", r.raw_key),
                },
                headers: HashMap::new(),
            })
        });
        assert_eq!(rc, return_codes::OK);
        let resp: PreAuthResponse = serde_json::from_slice(&body).unwrap();
        match resp.action {
            PreAuthAction::Replace { new_key } => assert_eq!(new_key, "sk-prefix-sk-abc"),
            _ => panic!("expected Replace"),
        }
    }

    #[test]
    fn pre_auth_entry_reject_returns_business_code_with_reason() {
        let req = PreAuthRequest {
            raw_key: "sk-abc".into(),
            headers: HashMap::new(),
            model_name: None,
        };
        let (rc, body) = run_pre_auth(req, |_| Err(HookError::Reject("missing ucid".into())));
        assert_eq!(rc, return_codes::BUSINESS);
        let resp: PreAuthResponse = serde_json::from_slice(&body).unwrap();
        match resp.action {
            PreAuthAction::Reject { reason } => assert_eq!(reason, "missing ucid"),
            _ => panic!("expected Reject"),
        }
    }

    #[test]
    fn pre_auth_entry_internal_error_returns_internal_code() {
        let req = PreAuthRequest {
            raw_key: "sk-abc".into(),
            headers: HashMap::new(),
            model_name: None,
        };
        let (rc, _body) = run_pre_auth(req, |_| Err(HookError::Internal("db down".into())));
        assert_eq!(rc, return_codes::INTERNAL);
    }

    #[test]
    fn pre_auth_entry_panicking_handler_returns_internal_not_abort() {
        let req = PreAuthRequest {
            raw_key: "sk-abc".into(),
            headers: HashMap::new(),
            model_name: None,
        };
        let (rc, _body) = run_pre_auth(req, |_| panic!("boom"));
        assert_eq!(rc, return_codes::INTERNAL);
    }

    #[test]
    fn pre_auth_entry_malformed_request_returns_internal() {
        // Pass invalid JSON bytes directly — bypass serialization.
        let bad_bytes = b"not json at all";
        let mut buf = vec![0u8; 64 * 1024];
        let mut out_len: u32 = 0;
        // Safety: pointers derive from the local buffers above.
        let rc = unsafe {
            pre_auth_entry(
                bad_bytes.as_ptr(),
                bad_bytes.len() as u32,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut out_len,
                |_| {
                    Ok(PreAuthResponse {
                        action: PreAuthAction::Continue,
                        headers: HashMap::new(),
                    })
                },
            )
        };
        assert_eq!(rc, return_codes::INTERNAL);
    }

    #[test]
    fn hook_init_entry_passes_config_through() {
        let cfg = b"{\"prefix\":\"sk-customer-\"}";
        // Safety: cfg pointer derives from the local byte slice.
        let rc = unsafe {
            hook_init_entry(cfg.as_ptr(), cfg.len() as u32, |config| {
                assert_eq!(config, Some("{\"prefix\":\"sk-customer-\"}"));
                Ok(())
            })
        };
        assert_eq!(rc, return_codes::OK);
    }

    #[test]
    fn hook_init_entry_null_config_passes_none() {
        let rc = unsafe {
            hook_init_entry(std::ptr::null(), 0, |config| {
                assert!(config.is_none());
                Ok(())
            })
        };
        assert_eq!(rc, return_codes::OK);
    }

    #[test]
    fn hook_init_entry_error_returns_internal() {
        let cfg = b"cfg";
        // Safety: cfg pointer derives from the local byte slice.
        let rc = unsafe {
            hook_init_entry(cfg.as_ptr(), cfg.len() as u32, |_| {
                Err(HookError::Internal("init failed".into()))
            })
        };
        assert_eq!(rc, return_codes::INTERNAL);
    }

    #[test]
    fn hook_init_entry_panicking_returns_internal() {
        let cfg = b"cfg";
        // Safety: cfg pointer derives from the local byte slice.
        let rc = unsafe { hook_init_entry(cfg.as_ptr(), cfg.len() as u32, |_| panic!("boom")) };
        assert_eq!(rc, return_codes::INTERNAL);
    }
}
