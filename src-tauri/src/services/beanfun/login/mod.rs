//! Login flows for the Beanfun service.
//!
//! Every submodule here is an `async` function (or small family of
//! functions) that drives one discrete HTTP round-trip of the WPF login
//! sequence. The flows are composed by higher-level orchestrators (added
//! in later chunks) that call each step in order, handling branching
//! (TOTP required / advance-check required / QR-code polling) as typed
//! [`super::LoginError`] variants.
//!
//! # Why split per step?
//!
//! The WPF source inlines the entire flow inside one giant `try` block per
//! method (`TwRegularLogin`, `HkRegularLogin`, `QRCodeLogin`). That makes
//! unit-testing any individual step difficult without mocking the whole
//! sequence. Splitting each HTTP call into its own function lets us:
//!
//! - Test each step against a tiny wiremock expectation.
//! - Reuse shared steps (e.g. `get_session_key`) across all three login
//!   methods without duplicating code.
//! - Surface per-step errors via the typed [`super::LoginError`] enum.

pub mod account_login;
pub mod check_account_type;
pub mod completed;
pub mod gamepass;
pub mod hk_error;
pub mod hk_regular;
pub mod index;
pub mod init_login;
pub mod logout;
pub mod orchestrator;
pub mod qr_finalize;
pub mod qr_init;
pub mod qr_poll;
pub mod registered_device;
pub mod return_aspx;
pub mod send_login;
pub mod session_key;
pub mod totp;
pub mod totp_challenge;
pub mod tw_regular;

pub use account_login::{account_login, AccountLoginOutcome};
pub use check_account_type::{check_account_type, CheckAccountOutcome};
pub use completed::login_completed;
pub use gamepass::{
    inject_webview_cookies, seed_webview_cookies_from_client, try_complete_gamepass_login,
};
pub use hk_error::{extract_hk_error_signal, HkErrorSignal};
pub use hk_regular::login_hk_regular;
pub use index::{get_login_index, LoginIndex};
pub use init_login::check_recaptcha_required;
pub use logout::logout;
pub use orchestrator::{login_with, LoginMethod};
pub use qr_finalize::finalize_qr_login;
pub use qr_init::{init_qr_login, normalize_beanfun_app_deeplink, QrLoginInit};
pub use qr_poll::{poll_qr_login_status, QrPollOutcome};
pub use registered_device::login_registered_device;
pub use return_aspx::post_return_aspx;
pub use send_login::send_login;
pub use session_key::get_session_key;
pub use totp::login_totp;
pub use totp_challenge::TotpChallenge;
pub use tw_regular::{
    login_tw_regular, tw_login_resume, tw_login_start, RecaptchaStep, TwLoginContext, TwStepOutcome,
};

use std::fmt;

use serde::de::{self, Deserializer, Visitor};

use crate::services::beanfun::{BeanfunClient, LoginError};

// -----------------------------------------------------------------------------
// Shared request helpers
// -----------------------------------------------------------------------------

/// Fail with [`LoginError::Unknown`] when `resp` is not a 2xx. Keeps
/// every login step's "non-success shortcut" to one line so the error
/// text stays consistent across the flow.
///
/// Does **not** handle 3xx as success — the one step that needs that
/// (`return.aspx`) inspects the status itself.
pub(crate) fn ensure_success(resp: &reqwest::Response, step: &str) -> Result<(), LoginError> {
    if !resp.status().is_success() {
        return Err(LoginError::Unknown(format!(
            "{step} returned HTTP {}",
            resp.status()
        )));
    }
    Ok(())
}

/// Resolve against the response URL, including relative Location headers.
/// Each caller checks the destination for its own phase before sending.
pub(crate) fn redirect_target(resp: &reqwest::Response) -> Result<url::Url, LoginError> {
    if !matches!(resp.status().as_u16(), 301..=303 | 307 | 308) {
        return Err(LoginError::InvalidUrl(
            "unexpected login redirect status".into(),
        ));
    }
    resp.headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .filter(|location| !location.trim().is_empty())
        .and_then(|location| resp.url().join(location).ok())
        .ok_or_else(|| LoginError::InvalidUrl("missing or invalid login redirect".into()))
}

/// Both login phases must post to the same origin with the same form token.
/// Refuse to replay these requests (in particular, the password) on redirects.
fn login_post(
    client: &BeanfunClient,
    url: url::Url,
    verification_token: &str,
    referer: &str,
) -> reqwest::RequestBuilder {
    let origin = url.origin().ascii_serialization();
    client
        .http_no_redirect()
        .post(url)
        .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
        .header(reqwest::header::REFERER, referer)
        .header("X-Requested-With", "XMLHttpRequest")
        .header("RequestVerificationToken", verification_token)
        // Fetch-context headers describing a same-origin `fetch()`/XHR (issues
        // #313/#315/#318, task spec §8). A reCAPTCHA token is solved in a real
        // WebView but replayed on this reqwest POST; if the POST doesn't look
        // like the page's own fetch, beanfun bot-flags it and rejects the token
        // — eventually locking the IP for ~15 min ("資料驗證錯誤次數已達上限").
        //
        // The constant browser fingerprint — `sec-ch-ua*` + `Accept-Language`
        // — is NOT set here anymore: it moved to the client-level default
        // headers (`client::browser_default_headers`) so the page-fetch GETs
        // carry it too, matching MapleLink. Only the per-request-kind headers
        // live here. The `sec-ch-ua` value still tracks
        // `client::DEFAULT_USER_AGENT`'s Chrome major (150) via that constant.
        .header("Sec-Fetch-Site", "same-origin")
        .header("Sec-Fetch-Mode", "cors")
        .header("Sec-Fetch-Dest", "empty")
        // A same-origin browser fetch always carries an `Origin` header on a
        // POST; reqwest does not add one, and its absence is a bot tell.
        .header(reqwest::header::ORIGIN, origin)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/json; charset=utf-8",
        )
    // NOTE: deliberately NOT sending `Cache-Control`/`Pragma: no-cache`.
    // beanfun's login page issues a plain `fetch()` for CheckAccountType /
    // AccountLogin, and a plain fetch does NOT add those headers — sending
    // them makes the POST look scripted (curl-like) and bumps the bot-risk
    // score that pops reCAPTCHA. The MapleLink client omits them and logs
    // in clean on the same IP.
}

/// `true` when a login-step `Message` string signals that the server
/// wants a reCAPTCHA token for this attempt.
///
/// beanfun surfaces the demand either as a `ResultData.IsRecaptcha`
/// boolean (checked separately by each step) or as a human message
/// containing "機器人" (as in "請點選「我不是機器人」"). Matching the
/// substring keeps us robust to the exact wording the server uses.
pub(crate) fn message_demands_recaptcha(message: &str) -> bool {
    message.contains("機器人")
}

/// Capture every unexpired token visible to the portal root. When a host
/// and a parent both set bfWebToken, expiring one must not make the other
/// look newly issued.
pub(super) fn portal_tokens(client: &BeanfunClient) -> Vec<String> {
    let store = client.cookie_store();
    let guard = store
        .lock()
        .expect("cookie store mutex must not be poisoned");
    guard
        .matches(&client.config().endpoints.portal_base)
        .into_iter()
        .filter(|c| c.name().eq_ignore_ascii_case("bfWebToken") && !c.value().trim().is_empty())
        .map(|c| c.value().to_owned())
        .collect()
}

/// Preserve HK's first-match lookup. Reject conflicting TW sessions instead
/// of choosing one based on the cookie store's iteration order.
pub(super) fn read_bfwebtoken_from_jar(client: &BeanfunClient) -> Option<String> {
    let mut tokens = portal_tokens(client).into_iter();
    let token = tokens.next()?;
    if client.config().region == super::LoginRegion::TW && tokens.any(|other| other != token) {
        return None;
    }
    Some(token)
}

// -----------------------------------------------------------------------------
// Shared response-parsing helpers
// -----------------------------------------------------------------------------

/// Report only the parse location and size. Login responses may contain secrets.
pub(crate) fn parse_step_json<T>(text: &str, step: &str) -> Result<T, LoginError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_str(text).map_err(|e| {
        tracing::warn!(
            step,
            line = e.line(),
            column = e.column(),
            body_len = text.len(),
            "login step JSON parse failed"
        );
        LoginError::from(e)
    })
}

/// Serde `deserialize_with` helper mimicking Newtonsoft
/// `JToken.ToString()` semantics.
///
/// # Why this exists (P3 parity fix)
///
/// WPF reads the login-response fields `ResultCode` / `Result` /
/// `ResultMessage` / `ResultData.Captcha` via `JToken.ToString()`,
/// which silently coerces **any** JSON scalar (string / integer /
/// float / boolean / null) into its string form:
///
/// ```csharp
/// // BeanfunClient.Login.cs L97-99
/// string resultCode = loginJson["ResultCode"]?.ToString();
/// string result     = loginJson["Result"]?.ToString();
/// string resultMsg  = loginJson["ResultMessage"]?.ToString() ?? "";
/// ```
///
/// Beanfun's production server genuinely returns these fields as
/// integers in some branches (e.g. `ResultCode: 1` instead of
/// `ResultCode: "1"`). A strict `#[serde(rename = "ResultCode")]
/// result_code: Option<String>` on the Rust side therefore blows up
/// with `invalid type: integer 1, expected a string` — a regression
/// against WPF that only surfaces against the live server.
///
/// Applying `#[serde(deserialize_with = "deserialize_jtoken_to_string")]`
/// to the same set of fields restores the WPF lenient behaviour for
/// those specific call sites without weakening strict typing
/// elsewhere (other Beanfun endpoints use `(int)` / `(string)` casts
/// in WPF, which mirror strict serde behaviour and therefore do not
/// need this helper).
///
/// # Semantics
///
/// | JSON token    | Returned `Option<String>` |
/// |---------------|---------------------------|
/// | `"foo"`       | `Some("foo")`             |
/// | `1` (int)     | `Some("1")`               |
/// | `-1`          | `Some("-1")`              |
/// | `1.5` (float) | `Some("1.5")`             |
/// | `true`        | `Some("True")`  (matches .NET `bool.ToString()`) |
/// | `false`       | `Some("False")` (matches .NET `bool.ToString()`) |
/// | `null`        | `None`                    |
/// | missing key   | `None` (requires `#[serde(default)]` on field) |
///
/// Objects and arrays are rejected with a standard serde type-mismatch
/// error — Newtonsoft's `JToken.ToString()` would return a JSON
/// substring for those, but no observed Beanfun field returns a
/// nested value where a scalar is expected, so accepting them here
/// would only mask a future response-shape regression.
///
/// # Placement (SRP)
///
/// The helper lives here rather than in `services/beanfun/mod.rs`
/// because, at the time of writing, only the login flow exercises
/// the WPF `.ToString()` pattern. Hoisting to a broader module on
/// first speculative need would violate YAGNI; the second call site
/// outside `login/` is the promotion trigger.
pub(super) fn deserialize_jtoken_to_string<'de, D>(de: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct JTokenVisitor;

    impl<'de> Visitor<'de> for JTokenVisitor {
        type Value = Option<String>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a JSON scalar (string, integer, float, boolean, or null)")
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(v.to_owned()))
        }

        fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(v))
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(v.to_string()))
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(v.to_string()))
        }

        fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(v.to_string()))
        }

        fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            // .NET `bool.ToString()` returns "True" / "False" with the
            // first letter capitalised — match it verbatim so any
            // downstream code that compares against those exact
            // strings continues to work.
            Ok(Some(if v {
                "True".to_owned()
            } else {
                "False".to_owned()
            }))
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_some<D>(self, d: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            d.deserialize_any(JTokenVisitor)
        }
    }

    de.deserialize_any(JTokenVisitor)
}

#[cfg(test)]
mod helper_tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Wrapper {
        #[serde(default, deserialize_with = "deserialize_jtoken_to_string")]
        v: Option<String>,
    }

    fn parse(json: &str) -> Option<String> {
        serde_json::from_str::<Wrapper>(json).expect("valid JSON").v
    }

    #[test]
    fn string_value_passes_through_unchanged() {
        assert_eq!(parse(r#"{"v":"hello"}"#), Some("hello".to_owned()));
    }

    #[test]
    fn positive_integer_coerces_to_string() {
        // The specific WPF-parity case: Beanfun server returns
        // `ResultCode: 1` and WPF's `.ToString()` yields "1".
        assert_eq!(parse(r#"{"v":1}"#), Some("1".to_owned()));
    }

    #[test]
    fn negative_integer_coerces_to_string() {
        assert_eq!(parse(r#"{"v":-1}"#), Some("-1".to_owned()));
    }

    #[test]
    fn float_coerces_to_string() {
        // No observed Beanfun field uses floats, but the coercion
        // should still succeed rather than reject the payload — this
        // pins the contract against a future server change.
        assert_eq!(parse(r#"{"v":1.5}"#), Some("1.5".to_owned()));
    }

    #[test]
    fn bool_true_matches_dot_net_capitalisation() {
        // .NET `true.ToString()` → "True" (capital T).
        assert_eq!(parse(r#"{"v":true}"#), Some("True".to_owned()));
    }

    #[test]
    fn bool_false_matches_dot_net_capitalisation() {
        assert_eq!(parse(r#"{"v":false}"#), Some("False".to_owned()));
    }

    #[test]
    fn null_becomes_none() {
        assert_eq!(parse(r#"{"v":null}"#), None);
    }

    #[test]
    fn missing_key_becomes_none() {
        assert_eq!(parse(r#"{}"#), None);
    }

    #[test]
    fn object_value_is_rejected() {
        assert!(serde_json::from_str::<Wrapper>(r#"{"v":{"a":1}}"#).is_err());
    }

    #[test]
    fn array_value_is_rejected() {
        assert!(serde_json::from_str::<Wrapper>(r#"{"v":[1,2]}"#).is_err());
    }

    #[test]
    fn parse_step_json_surfaces_login_error_on_malformed_body() {
        #[derive(Debug, serde::Deserialize)]
        struct T {
            #[allow(dead_code)]
            x: String,
        }
        let err = parse_step_json::<T>("not json", "TestStep").unwrap_err();
        assert!(matches!(err, LoginError::Json(_)));
    }
}
