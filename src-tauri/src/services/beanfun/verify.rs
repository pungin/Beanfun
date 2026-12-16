//! Advance-check verify flow — port of `BeanfunClient.Verify.cs` +
//! `MainWindow.xaml.cs::reLoadVerifyPage` / `verifyWorker_DoWork`.
//!
//! Triggered when [`super::LoginError::AdvanceCheckRequired`] surfaces
//! mid-login: the server demands the user solve a captcha + re-enter a
//! second authentication factor (email / SMS code) on
//! `https://auth.games.gamania.com/LoginCheck/AdvanceCheck.aspx`
//! before account_login can succeed.
//!
//! ```text
//!   1. GET  AdvanceCheck.aspx                 -> HTML form (viewstate, captcha id, auth-type label)
//!   2. GET  BotDetectCaptcha.ashx?...         -> raw image bytes for the user
//!   3. POST AdvanceCheck.aspx                 -> classified outcome (success / server msg / wrong captcha / wrong auth info)
//! ```
//!
//! TW verification stays on the configured identity origin. HK retains the
//! legacy newlogin endpoint for regular and TOTP challenges.
//!
//! # State model
//!
//! Same shape as the rest of P3/P4: every call takes
//! `&BeanfunClient` plus pure inputs. The optional "where to GET the
//! verify page from" is threaded **through**
//! [`LoginError::AdvanceCheckRequired`]'s `url: Option<String>` field
//! (set by [`super::login::account_login()`] on TW resultCode 2,
//! L186), so this module holds **no** mutable state. WPF stores
//! `advanceCheckUrl`, `verifyFormAction`, `verifyViewStateGenerator`,
//! `samplecaptcha`, `viewstate`, `eventvalidation` on the
//! `BeanfunClient` / `MainWindow` instance; we instead bundle them
//! into a [`VerifyPageInfo`] value the caller passes back into
//! [`submit_verify`].
//!
//! # Outcome classification
//!
//! `verifyWorker_DoWork` (`MainWindow.xaml.cs` L2616-2679) interprets
//! the POST response with three checks:
//!
//! | Response shape                                     | WPF action                              | [`VerifyOutcome`] variant |
//! |----------------------------------------------------|-----------------------------------------|---------------------------|
//! | Contains `alert('資料已驗證成功')`                 | `e.Result = true` → `do_Login`          | [`VerifyOutcome::Success`] |
//! | Contains `alert('其他訊息')`                       | `MessageBox.Show(msg)`                  | [`VerifyOutcome::ServerMessage`] |
//! | No `alert`, contains `圖形驗證碼輸入錯誤`          | `MessageBox.Show(WrongCaptcha)`         | [`VerifyOutcome::WrongCaptcha`] |
//! | No `alert`, no `圖形驗證碼輸入錯誤`                | `MessageBox.Show(WrongAuthInfo)`        | [`VerifyOutcome::WrongAuthInfo`] |
//!
//! All four outcomes are **HTTP 200 OK** business results, so
//! [`submit_verify`] returns them through `Ok(VerifyOutcome)`. Only
//! transport / parse failures take the `Err` channel.
//!
//! # WPF dev artifacts (NOT ported)
//!
//! - `Debug.WriteLine($"[Captcha] ...")` (L50 / L63 in Verify.cs):
//!   diagnostic logging, no behavioural effect.
//! - `BitmapImage` decoding (L54-59 in Verify.cs): WPF's UI layer
//!   converts the bytes to an in-memory image. Our Rust port returns
//!   raw `Vec<u8>` and lets the Tauri command layer base64-encode for
//!   the frontend `<img>`.

use std::sync::OnceLock;

use regex::Regex;
use reqwest::{header, Response};
use url::Url;

use crate::core::parser::{capture_first, extract_viewstate};
use crate::services::beanfun::client::{same_origin, BeanfunClient};
use crate::services::beanfun::error::LoginError;
use crate::services::beanfun::login::{ensure_success, redirect_target};

// -----------------------------------------------------------------------------
// Public API — types
// -----------------------------------------------------------------------------

/// Parsed shape of an `AdvanceCheck.aspx` page.
///
/// Built by [`get_verify_page_info`] from the server's HTML; consumed
/// by [`submit_verify`]. `viewstate_generator` is `Option` because
/// WPF stores it only when present (`MainWindow.xaml.cs` L766-770);
/// every other field is required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyPageInfo {
    /// `__VIEWSTATE` hidden field — required.
    pub viewstate: String,
    /// `__VIEWSTATEGENERATOR` hidden field — optional per WPF
    /// `MainWindow.xaml.cs` L766-770.
    pub viewstate_generator: Option<String>,
    /// `__EVENTVALIDATION` hidden field — required.
    pub event_validation: String,
    /// `LBD_VCID_*` captcha id — required. Becomes the `t=` query
    /// parameter on the captcha image URL **and** the
    /// `LBD_VCID_c_logincheck_advancecheck_samplecaptcha` form field
    /// on submit.
    pub samplecaptcha: String,
    /// `lblAuthType` label text — required. UI surfaces this so the
    /// user knows whether they're being asked for an email or SMS
    /// code.
    pub lbl_auth_type: String,
    /// Final identity page, used to resolve the action and as its Referer.
    pub page_url: Url,
    /// Validated form action including any query string.
    pub form_action: String,
}

/// Classified outcome of a [`submit_verify`] call.
///
/// All four variants are valid HTTP-200 responses; this enum captures
/// the four ways `verifyWorker_DoWork` (`MainWindow.xaml.cs`
/// L2616-2679) reads the response body. See module docs for the
/// classification table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// `alert('資料已驗證成功');` — caller should resume the login flow.
    Success,
    /// `alert('其他訊息');` — server returned a non-success, non-captcha
    /// alert. WPF renders the message verbatim; we carry it for the UI
    /// to display / localise.
    ServerMessage(String),
    /// No `alert`, body contains `圖形驗證碼輸入錯誤` — captcha mistyped.
    WrongCaptcha,
    /// No `alert`, body lacks the captcha-error string — typically
    /// "wrong auth info" (email/SMS code). WPF shows a generic
    /// `WrongAuthInfo` resource string.
    WrongAuthInfo,
}

// -----------------------------------------------------------------------------
// Public API — functions
// -----------------------------------------------------------------------------

/// Step 1 — fetch the AdvanceCheck.aspx HTML and parse it into a
/// [`VerifyPageInfo`].
///
/// `advance_check_url` is whatever
/// [`LoginError::AdvanceCheckRequired::url`] carried out of the
/// upstream login call. Without an override, use the regional default.
///
/// # Errors
///
/// - [`LoginError::ServerMessage`] when the page contains an
///   `alert('...')` script (per `reLoadVerifyPage` L805-810 which
///   surfaces the alert text as the errmsg).
/// - [`LoginError::VerifyMissingViewState`] /
///   [`LoginError::VerifyMissingEventValidation`] /
///   [`LoginError::VerifyMissingSampleCaptcha`] /
///   [`LoginError::VerifyMissingLblAuthType`] for missing required fields
///   — also the path the HK + cross-domain-cookie failure mode would
///   land on, if the server returns a generic placeholder page instead
///   of the expected verify form.
pub async fn get_verify_page_info(
    client: &BeanfunClient,
    advance_check_url: Option<&str>,
) -> Result<VerifyPageInfo, LoginError> {
    let url = advance_url(client, advance_check_url)?;
    let resp = client.http_no_redirect().get(url).send().await?;
    let resp = follow_verification_redirects(client, resp, false).await?;
    ensure_success(&resp, "AdvanceCheck.aspx (GET)")?;
    let page = resp.url().clone();
    let body = client.bounded_text(resp).await?;
    parse_verify_page(client, &page, &body)
}

/// Step 2 — fetch the captcha image bytes for `samplecaptcha`.
///
/// `samplecaptcha` is the value of [`VerifyPageInfo::samplecaptcha`].
/// The returned bytes are typically a PNG; the Tauri command layer is
/// expected to base64-encode them for an `<img src="data:...">`.
///
/// Mirrors `BeanfunClient.Verify.cs::getVerifyCaptcha` L35-67 with the
/// same `< 500 bytes` rejection threshold (L48).
///
/// # Errors
///
/// - [`LoginError::VerifyCaptchaImageTooSmall`] when the response body
///   is < 500 bytes — matches WPF's `buffer.Length < 500` check that
///   returns `null` (treated as "captcha load failed").
pub async fn get_verify_captcha(
    client: &BeanfunClient,
    samplecaptcha: &str,
) -> Result<Vec<u8>, LoginError> {
    let url = build_captcha_url(client, samplecaptcha)?;
    let resp = client.http_no_redirect().get(url).send().await?;
    let resp = follow_verification_redirects(client, resp, false).await?;
    ensure_success(&resp, "BotDetectCaptcha.ashx")?;
    let bytes = bounded_bytes(client, resp).await?;
    if bytes.len() < CAPTCHA_MIN_SIZE {
        return Err(LoginError::VerifyCaptchaImageTooSmall {
            actual: bytes.len(),
        });
    }
    Ok(bytes)
}

/// Step 3 — submit the verify form with `verify_code` (auth code) and
/// `captcha_code` (typed-out captcha) and classify the response.
///
/// Mirrors `BeanfunClient.Verify.cs::verify` L69-100 (POST with the
/// 8-field form) plus `MainWindow.xaml.cs::verifyWorker_DoWork`
/// L2616-2679 (response classification).
///
/// # Errors
///
/// Transport / parse failures bubble through the usual variants.
pub async fn submit_verify(
    client: &BeanfunClient,
    page_info: &VerifyPageInfo,
    verify_code: &str,
    captcha_code: &str,
) -> Result<VerifyOutcome, LoginError> {
    let form = build_verify_form(page_info, verify_code, captcha_code);
    let page = verification_url(
        client,
        &client.config().endpoints.newlogin_base,
        page_info.page_url.as_str(),
    )?;
    let action = verification_url(client, &page, &page_info.form_action)?;
    let resp = client
        .http_no_redirect()
        .post(action.clone())
        .header(header::ORIGIN, action.origin().ascii_serialization())
        .header(header::REFERER, page.as_str())
        .form(&form)
        .send()
        .await?;
    let resp = follow_verification_redirects(client, resp, true).await?;
    ensure_success(&resp, "AdvanceCheck.aspx (POST)")?;
    let body = client.bounded_text(resp).await?;
    Ok(classify_verify_response(&body))
}

// -----------------------------------------------------------------------------
// Private helpers — URL construction
// -----------------------------------------------------------------------------

/// Static fallback path used when the upstream login call did not
/// surface an `advanceCheckUrl`. Joined onto `newlogin_base` so
/// wiremock tests can route this onto the mock server transparently.
const ADVANCE_CHECK_PATH: &str = "LoginCheck/AdvanceCheck.aspx";

/// Captcha endpoint path — same `LoginCheck/` parent.
const BOT_DETECT_CAPTCHA_PATH: &str = "LoginCheck/BotDetectCaptcha.ashx";

/// Fixed `c=` query parameter on the captcha URL — the WPF source
/// hardcodes this exact key (L44 in Verify.cs).
const CAPTCHA_C_KEY: &str = "c_logincheck_advancecheck_samplecaptcha";

/// WPF `getVerifyCaptcha` rejects images < 500 bytes (L48). The
/// threshold is empirical (real PNG captchas are several KB) and
/// guards against the server returning an HTML error page in place
/// of an image without setting a proper non-2xx status.
const CAPTCHA_MIN_SIZE: usize = 500;

/// The caller may supply an absolute URL, a path relative to the identity
/// host, or a filename relative to the default challenge page.
pub(super) fn advance_url(client: &BeanfunClient, target: Option<&str>) -> Result<Url, LoginError> {
    let default = client.newlogin_url(ADVANCE_CHECK_PATH)?;
    let Some(target) = target.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(default);
    };
    let path = target.split(['?', '#']).next().unwrap_or_default();
    let base = if target.starts_with('?')
        || path
            .trim_start_matches("./")
            .eq_ignore_ascii_case("AdvanceCheck.aspx")
    {
        &default
    } else {
        &client.config().endpoints.newlogin_base
    };
    verification_url(client, base, target)
}

fn verification_url(client: &BeanfunClient, base: &Url, target: &str) -> Result<Url, LoginError> {
    let url = base
        .join(target)
        .map_err(|_| LoginError::InvalidUrl("invalid verification URL".into()))?;
    if !same_origin(&url, &client.config().endpoints.newlogin_base) {
        return Err(LoginError::InvalidUrl(
            "unexpected verification origin".into(),
        ));
    }
    Ok(url)
}

async fn follow_verification_redirects(
    client: &BeanfunClient,
    mut resp: Response,
    mut posted: bool,
) -> Result<Response, LoginError> {
    for _ in 0..5 {
        if !resp.status().is_redirection() {
            return Ok(resp);
        }
        let next = redirect_target(&resp)?;
        if !same_origin(&next, &client.config().endpoints.newlogin_base) {
            return Err(LoginError::InvalidUrl(
                "unexpected verification redirect".into(),
            ));
        }
        // Never replay a submitted verification code automatically.
        if posted && matches!(resp.status().as_u16(), 307 | 308) {
            return Err(LoginError::InvalidUrl(
                "unexpected verification redirect status".into(),
            ));
        }
        resp = client.http_no_redirect().get(next).send().await?;
        posted = false;
    }
    Err(LoginError::InvalidUrl(
        "too many verification redirects".into(),
    ))
}

fn build_captcha_url(client: &BeanfunClient, samplecaptcha: &str) -> Result<url::Url, LoginError> {
    let mut url = client.newlogin_url(BOT_DETECT_CAPTCHA_PATH)?;
    url.query_pairs_mut()
        .append_pair("get", "image")
        .append_pair("c", CAPTCHA_C_KEY)
        .append_pair("t", samplecaptcha);
    Ok(url)
}

// -----------------------------------------------------------------------------
// Private helpers — form construction
// -----------------------------------------------------------------------------

/// Build the 8 (or 7, when `__VIEWSTATEGENERATOR` is absent) form
/// fields the verify POST sends.
///
/// Field order matches `BeanfunClient.Verify.cs::verify` L79-88
/// exactly. `__VIEWSTATEGENERATOR` is conditional (per L81-82
/// `if (!string.IsNullOrEmpty(...))`); every other field is
/// unconditional.
fn build_verify_form<'a>(
    page_info: &'a VerifyPageInfo,
    verify_code: &'a str,
    captcha_code: &'a str,
) -> Vec<(&'static str, &'a str)> {
    let mut form: Vec<(&'static str, &'a str)> =
        Vec::with_capacity(if page_info.viewstate_generator.is_some() {
            8
        } else {
            7
        });

    form.push(("__VIEWSTATE", page_info.viewstate.as_str()));
    if let Some(gen) = page_info.viewstate_generator.as_deref() {
        form.push(("__VIEWSTATEGENERATOR", gen));
    }
    form.push(("__EVENTVALIDATION", page_info.event_validation.as_str()));
    form.push(("txtVerify", verify_code));
    form.push(("CodeTextBox", captcha_code));
    form.push(("imgbtnSubmit.x", "19"));
    form.push(("imgbtnSubmit.y", "23"));
    form.push((
        "LBD_VCID_c_logincheck_advancecheck_samplecaptcha",
        page_info.samplecaptcha.as_str(),
    ));
    form
}

// -----------------------------------------------------------------------------
// Private helpers — bounded byte read (sibling of BeanfunClient::bounded_text)
// -----------------------------------------------------------------------------

/// Stream `resp` into a `Vec<u8>`, capped at
/// [`super::ClientConfig::max_body_size`].
///
/// Mirrors [`BeanfunClient::bounded_text`] but skips the UTF-8
/// validation pass — captcha responses are PNG bytes, not text.
/// Lives here rather than on [`BeanfunClient`] because it is the
/// only byte-returning call across the entire service surface;
/// promoting it to a public client method would invite misuse.
async fn bounded_bytes(client: &BeanfunClient, resp: Response) -> Result<Vec<u8>, LoginError> {
    let cap = client.config().max_body_size;

    if let Some(reported) = resp.content_length() {
        let reported = reported as usize;
        if reported > cap {
            return Err(LoginError::BodyTooLarge {
                limit: cap,
                actual: reported,
            });
        }
    }

    let mut resp = resp;
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > cap {
            return Err(LoginError::BodyTooLarge {
                limit: cap,
                actual: buf.len() + chunk.len(),
            });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

// -----------------------------------------------------------------------------
// Private helpers — HTML parsing
// -----------------------------------------------------------------------------

/// Memoised regex for the inline `<script>alert('...')</script>` shape
/// `MainWindow.xaml.cs::reLoadVerifyPage` L806 looks for. Same
/// pattern is reused by `verifyWorker_DoWork` L2634 — capturing the
/// quoted message body in group 1.
fn alert_message_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"alert\('(.*)'\);"#).expect("alert regex must compile"))
}

/// Captcha id (`LBD_VCID_*`) hidden field. WPF L781:
/// `id="LBD_VCID_[^"]+"[^>]+value="([^"]+)"`.
fn samplecaptcha_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"id="LBD_VCID_[^"]+"[^>]+value="([^"]+)""#)
            .expect("samplecaptcha regex must compile")
    })
}

/// `lblAuthType` label content. WPF L789:
/// `id="lblAuthType">([^<]+)<`.
fn lbl_auth_type_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"id="lblAuthType">([^<]+)<"#).expect("lblAuthType regex must compile")
    })
}

/// Resolve the form against the actual page, including its query when the
/// action is empty or omitted. Decode HTML entities only on the HTML boundary.
fn form_action(html: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"(?is)<form\b[^>]*?\saction\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#)
            .expect("form action regex must compile")
    });
    re.captures(html)
        .and_then(|caps| (1..=3).find_map(|i| caps.get(i)))
        .map(|m| html_escape::decode_html_entities(m.as_str()).into_owned())
        .unwrap_or_default()
}

/// Parse `html` into a [`VerifyPageInfo`].
///
/// Pure function — no I/O. Extracted so unit tests can cover every
/// missing-field branch without spinning up wiremock.
///
/// # 1:1 alignment notes
///
/// WPF `reLoadVerifyPage` (`MainWindow.xaml.cs` L753-814) checks
/// fields in this order: `__VIEWSTATE` → `__VIEWSTATEGENERATOR`
/// (optional) → `__EVENTVALIDATION` → captcha id → auth-type
/// label → form action (optional) → alert. We preserve the same
/// order so error reporting matches WPF exactly when multiple
/// fields are missing.
///
/// The alert check is **last** intentionally: WPF still loads the
/// other fields onto `bfClient` / `verifyPage` before returning
/// the alert message, but for our purposes the alert short-circuits
/// the rest of the flow (caller will not POST the form), so an
/// alert with otherwise-malformed HTML still surfaces as
/// [`LoginError::ServerMessage`] via this branch.
fn parse_verify_page(
    client: &BeanfunClient,
    page: &Url,
    html: &str,
) -> Result<VerifyPageInfo, LoginError> {
    let viewstate_form = extract_viewstate(html).map_err(|_| LoginError::VerifyMissingViewState)?;
    let event_validation = viewstate_form
        .event_validation
        .ok_or(LoginError::VerifyMissingEventValidation)?;
    let samplecaptcha =
        capture_first(samplecaptcha_regex(), html).ok_or(LoginError::VerifyMissingSampleCaptcha)?;
    let lbl_auth_type =
        capture_first(lbl_auth_type_regex(), html).ok_or(LoginError::VerifyMissingLblAuthType)?;

    if let Some(msg) = capture_first(alert_message_regex(), html) {
        return Err(LoginError::ServerMessage(msg));
    }

    let form_action = verification_url(client, page, &form_action(html))?.to_string();

    Ok(VerifyPageInfo {
        page_url: page.clone(),
        viewstate: viewstate_form.viewstate,
        viewstate_generator: viewstate_form.viewstate_generator,
        event_validation,
        samplecaptcha,
        lbl_auth_type,
        form_action,
    })
}

// -----------------------------------------------------------------------------
// Private helpers — response classification
// -----------------------------------------------------------------------------

/// Hard-coded server-string sentinels. These are Chinese strings the
/// server returns verbatim, not localisable resources — WPF compares
/// against them with `Contains` at `MainWindow.xaml.cs` L2642 and
/// L2653.
const ALERT_SUCCESS_KEYWORD: &str = "資料已驗證成功";
const WRONG_CAPTCHA_KEYWORD: &str = "圖形驗證碼輸入錯誤";

/// Classify a verify POST response body into one of the four
/// [`VerifyOutcome`] variants.
///
/// Pure function — no I/O. Mirrors `verifyWorker_DoWork`
/// `MainWindow.xaml.cs` L2634-2661 step by step:
///
/// 1. If body matches `alert\\('(.*)'\\);` → look at the captured msg:
///    - msg contains `資料已驗證成功` → [`VerifyOutcome::Success`]
///    - else → [`VerifyOutcome::ServerMessage`] carrying the captured `msg`
/// 2. Else (no alert):
///    - body contains `圖形驗證碼輸入錯誤` → [`VerifyOutcome::WrongCaptcha`]
///    - else → [`VerifyOutcome::WrongAuthInfo`]
fn classify_verify_response(body: &str) -> VerifyOutcome {
    if let Some(msg) = capture_first(alert_message_regex(), body) {
        if msg.contains(ALERT_SUCCESS_KEYWORD) {
            VerifyOutcome::Success
        } else {
            VerifyOutcome::ServerMessage(msg)
        }
    } else if body.contains(WRONG_CAPTCHA_KEYWORD) {
        VerifyOutcome::WrongCaptcha
    } else {
        VerifyOutcome::WrongAuthInfo
    }
}

// -----------------------------------------------------------------------------
// Tests (pure helpers; integration tests live in tests/verify.rs)
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::beanfun::client::{ClientConfig, LoginRegion};

    fn tw_client() -> BeanfunClient {
        BeanfunClient::new(ClientConfig::for_region(LoginRegion::TW)).unwrap()
    }

    fn hk_client() -> BeanfunClient {
        BeanfunClient::new(ClientConfig::for_region(LoginRegion::HK)).unwrap()
    }

    // -------------------------------------------------------------------------
    // build_captcha_url
    // -------------------------------------------------------------------------

    #[test]
    fn captcha_url_includes_get_image_c_and_t_params() {
        let url = build_captcha_url(&tw_client(), "VCID_test_value").unwrap();
        let s = url.as_str();
        assert!(
            s.starts_with("https://auth.games.gamania.com/LoginCheck/BotDetectCaptcha.ashx?"),
            "got: {s}"
        );
        assert!(s.contains("get=image"), "got: {s}");
        assert!(
            s.contains("c=c_logincheck_advancecheck_samplecaptcha"),
            "got: {s}"
        );
        assert!(s.contains("t=VCID_test_value"), "got: {s}");
    }

    // -------------------------------------------------------------------------
    // build_default_advance_check_url
    // -------------------------------------------------------------------------

    #[test]
    fn tw_verification_is_pinned_to_the_exact_identity_origin() {
        let client = tw_client();
        let expected =
            "https://auth.games.gamania.com/LoginCheck/AdvanceCheck.aspx?sid=a%2Bb&next=%2F";
        for target in [
            expected,
            "/LoginCheck/AdvanceCheck.aspx?sid=a%2Bb&next=%2F",
            "LoginCheck/AdvanceCheck.aspx?sid=a%2Bb&next=%2F",
            "./AdvanceCheck.aspx?sid=a%2Bb&next=%2F",
            "?sid=a%2Bb&next=%2F",
        ] {
            assert_eq!(
                advance_url(&client, Some(target)).unwrap().as_str(),
                expected
            );
        }
        for target in [
            "http://auth.games.gamania.com/verify",
            "https://auth.games.gamania.com:4040/verify",
            "https://user:pass@auth.games.gamania.com/verify",
            "//auth.games.gamania.com.example.org/verify",
            "//login.games.gamania.com/verify",
            "https://tw.newlogin.beanfun.com/verify",
            "javascript:alert(1)",
        ] {
            assert!(advance_url(&client, Some(target)).is_err());
        }
    }

    #[test]
    fn form_keeps_the_page_query_without_action_and_accepts_official_absolute_action() {
        let client = tw_client();
        let page = advance_url(&client, Some("?sid=a%2Bb&n=1&n=2")).unwrap();
        for action in [
            "",
            "https://auth.games.gamania.com/step.aspx?sid=a%2Bb&amp;n=2",
        ] {
            let html = full_page().replace("AdvanceCheck.aspx?ReturnUrl=foo&amp;sid=BAR", action);
            let info = parse_verify_page(&client, &page, &html).unwrap();
            assert_eq!(
                info.form_action,
                if action.is_empty() {
                    page.as_str()
                } else {
                    "https://auth.games.gamania.com/step.aspx?sid=a%2Bb&n=2"
                }
            );
        }
    }

    #[test]
    fn default_advance_check_url_targets_tw_identity_host() {
        let url = advance_url(&tw_client(), None).unwrap().to_string();
        assert_eq!(
            url,
            "https://auth.games.gamania.com/LoginCheck/AdvanceCheck.aspx"
        );
    }

    // -------------------------------------------------------------------------
    #[test]
    fn hk_keeps_legacy_verification_origin() {
        let hk = hk_client();

        let default_url = advance_url(&hk, None).unwrap().to_string();
        assert_eq!(
            default_url, "https://tw.newlogin.beanfun.com/LoginCheck/AdvanceCheck.aspx",
            "HK client must still route AdvanceCheck.aspx GET to TW newlogin host"
        );

        let captcha_url = build_captcha_url(&hk, "VCID_HK_test").unwrap();
        assert!(
            captcha_url
                .as_str()
                .starts_with("https://tw.newlogin.beanfun.com/LoginCheck/BotDetectCaptcha.ashx?"),
            "HK client must still route BotDetectCaptcha.ashx GET to TW newlogin host, got: {captcha_url}"
        );
    }

    // -------------------------------------------------------------------------
    // build_verify_form
    // -------------------------------------------------------------------------

    fn page_info_with_generator() -> VerifyPageInfo {
        VerifyPageInfo {
            page_url: advance_url(&tw_client(), None).unwrap(),
            viewstate: "VS_TOK".into(),
            viewstate_generator: Some("GEN_TOK".into()),
            event_validation: "EV_TOK".into(),
            samplecaptcha: "VCID_TOK".into(),
            lbl_auth_type: "Email".into(),
            form_action: "https://auth.games.gamania.com/LoginCheck/AdvanceCheck.aspx".into(),
        }
    }

    fn page_info_without_generator() -> VerifyPageInfo {
        VerifyPageInfo {
            viewstate_generator: None,
            ..page_info_with_generator()
        }
    }

    #[test]
    fn verify_form_has_eight_fields_when_generator_present() {
        let info = page_info_with_generator();
        let form = build_verify_form(&info, "VCODE", "CCODE");
        assert_eq!(form.len(), 8);
        let names: Vec<&str> = form.iter().map(|(k, _)| *k).collect();
        assert_eq!(
            names,
            vec![
                "__VIEWSTATE",
                "__VIEWSTATEGENERATOR",
                "__EVENTVALIDATION",
                "txtVerify",
                "CodeTextBox",
                "imgbtnSubmit.x",
                "imgbtnSubmit.y",
                "LBD_VCID_c_logincheck_advancecheck_samplecaptcha",
            ]
        );
    }

    #[test]
    fn verify_form_drops_generator_when_absent() {
        let info = page_info_without_generator();
        let form = build_verify_form(&info, "VCODE", "CCODE");
        assert_eq!(form.len(), 7);
        let names: Vec<&str> = form.iter().map(|(k, _)| *k).collect();
        assert!(!names.contains(&"__VIEWSTATEGENERATOR"));
        assert_eq!(names[0], "__VIEWSTATE");
        assert_eq!(names[1], "__EVENTVALIDATION");
    }

    #[test]
    fn verify_form_uses_literal_19_and_23_for_imgbtn_coords() {
        let info = page_info_with_generator();
        let form = build_verify_form(&info, "v", "c");
        let pairs: std::collections::HashMap<&str, &str> = form.iter().copied().collect();
        assert_eq!(pairs["imgbtnSubmit.x"], "19");
        assert_eq!(pairs["imgbtnSubmit.y"], "23");
    }

    // -------------------------------------------------------------------------
    // parse_verify_page
    // -------------------------------------------------------------------------

    fn full_page() -> String {
        r#"
<html><body>
<form method="post" action="AdvanceCheck.aspx?ReturnUrl=foo&amp;sid=BAR" id="form1">
<input type="hidden" name="__VIEWSTATE" id="__VIEWSTATE" value="VS_FULL" />
<input type="hidden" name="__VIEWSTATEGENERATOR" id="__VIEWSTATEGENERATOR" value="GEN_FULL" />
<input type="hidden" name="__EVENTVALIDATION" id="__EVENTVALIDATION" value="EV_FULL" />
<input type="hidden" name="LBD_VCID_c_logincheck_advancecheck_samplecaptcha" id="LBD_VCID_c_logincheck_advancecheck_samplecaptcha" value="VCID_FULL" />
<span id="lblAuthType">Email</span>
</form>
</body></html>
"#
        .to_string()
    }

    #[test]
    fn parse_verify_page_happy_extracts_every_field() {
        let info = parse_verify_page(
            &tw_client(),
            &advance_url(&tw_client(), None).unwrap(),
            &full_page(),
        )
        .unwrap();
        assert_eq!(info.viewstate, "VS_FULL");
        assert_eq!(info.viewstate_generator.as_deref(), Some("GEN_FULL"));
        assert_eq!(info.event_validation, "EV_FULL");
        assert_eq!(info.samplecaptcha, "VCID_FULL");
        assert_eq!(info.lbl_auth_type, "Email");
        assert_eq!(
            info.form_action,
            "https://auth.games.gamania.com/LoginCheck/AdvanceCheck.aspx?ReturnUrl=foo&sid=BAR"
        );
    }

    #[test]
    fn parse_verify_page_missing_viewstate_is_typed_error() {
        let html = full_page().replace("VS_FULL", "");
        // After the replace, `__VIEWSTATE`'s value="" — extract_viewstate
        // matches `[^"]+` which requires ≥ 1 char, so it returns
        // ParserError::MissingViewState which we map to
        // VerifyMissingViewState.
        assert!(matches!(
            parse_verify_page(
                &tw_client(),
                &advance_url(&tw_client(), None).unwrap(),
                &html
            )
            .unwrap_err(),
            LoginError::VerifyMissingViewState
        ));
    }

    #[test]
    fn parse_verify_page_missing_event_validation_is_typed_error() {
        let html = full_page().replace(r#"value="EV_FULL""#, r#"value="""#);
        assert!(matches!(
            parse_verify_page(
                &tw_client(),
                &advance_url(&tw_client(), None).unwrap(),
                &html
            )
            .unwrap_err(),
            LoginError::VerifyMissingEventValidation
        ));
    }

    #[test]
    fn parse_verify_page_missing_samplecaptcha_is_typed_error() {
        let html = full_page().replace(r#"value="VCID_FULL""#, r#"value="""#);
        assert!(matches!(
            parse_verify_page(
                &tw_client(),
                &advance_url(&tw_client(), None).unwrap(),
                &html
            )
            .unwrap_err(),
            LoginError::VerifyMissingSampleCaptcha
        ));
    }

    #[test]
    fn parse_verify_page_missing_lbl_auth_type_is_typed_error() {
        let html = full_page().replace(
            r#"<span id="lblAuthType">Email</span>"#,
            r#"<span id="something_else">Email</span>"#,
        );
        assert!(matches!(
            parse_verify_page(
                &tw_client(),
                &advance_url(&tw_client(), None).unwrap(),
                &html
            )
            .unwrap_err(),
            LoginError::VerifyMissingLblAuthType
        ));
    }

    #[test]
    fn parse_verify_page_alert_short_circuits_with_server_message() {
        let html = full_page().replace("</form>", "</form><script>alert('帳號已被鎖定');</script>");
        match parse_verify_page(
            &tw_client(),
            &advance_url(&tw_client(), None).unwrap(),
            &html,
        )
        .unwrap_err()
        {
            LoginError::ServerMessage(msg) => assert_eq!(msg, "帳號已被鎖定"),
            other => panic!("expected ServerMessage, got {other:?}"),
        }
    }

    #[test]
    fn parse_verify_page_no_form_action_falls_back_to_default_url() {
        let html = full_page().replace(
            r#"action="AdvanceCheck.aspx?ReturnUrl=foo&amp;sid=BAR""#,
            "",
        );
        let info = parse_verify_page(
            &tw_client(),
            &advance_url(&tw_client(), None).unwrap(),
            &html,
        )
        .unwrap();
        assert_eq!(
            info.form_action,
            "https://auth.games.gamania.com/LoginCheck/AdvanceCheck.aspx"
        );
    }

    // -------------------------------------------------------------------------
    // classify_verify_response
    // -------------------------------------------------------------------------

    #[test]
    fn classify_alert_with_success_keyword_is_success() {
        let body = "<script>alert('資料已驗證成功');</script>";
        assert_eq!(classify_verify_response(body), VerifyOutcome::Success);
    }

    #[test]
    fn classify_alert_with_other_keyword_is_server_message() {
        let body = "<script>alert('帳號已被鎖定，請聯絡客服');</script>";
        assert_eq!(
            classify_verify_response(body),
            VerifyOutcome::ServerMessage("帳號已被鎖定，請聯絡客服".to_string())
        );
    }

    #[test]
    fn classify_no_alert_with_wrong_captcha_text_is_wrong_captcha() {
        let body = "<html>圖形驗證碼輸入錯誤，請重新輸入</html>";
        assert_eq!(classify_verify_response(body), VerifyOutcome::WrongCaptcha);
    }

    #[test]
    fn classify_no_alert_no_wrong_captcha_text_is_wrong_auth_info() {
        let body = "<html>some other content</html>";
        assert_eq!(classify_verify_response(body), VerifyOutcome::WrongAuthInfo);
    }
}
