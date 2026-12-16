//! Step 3 of the TW Regular flow: `POST Login/AccountLogin`.
//!
//! This is where credentials are actually validated. The server
//! multiplexes its outcome on a pair of string codes in the JSON
//! response; the truth table below mirrors WPF's `if/else` chain
//! **exactly** — note the asymmetry on `ResultCode == "1"` where only
//! `Result == "1"` triggers advance-check and *any other* `Result`
//! (including `""`, `null`, `"0"`, `"2"`, …) is treated as success:
//!
//! | `ResultCode` | `Result`        | Meaning                                       |
//! |:------------:|:----------------|:----------------------------------------------|
//! | `"1"`        | `"1"`           | advance-check needed (captcha / email)        |
//! | `"1"`        | anything else   | success – proceed to `SendLogin`              |
//! | `"2"`        | *any*           | advance-check needed, URL in `ResultMessage`  |
//! | anything else| *any*           | `ResultMessage` surfaced verbatim to the user |
//!
//! WPF reference: `Beanfun/Tools/BeanfunClient.Login.cs::TwRegularLogin`
//! L101-192. The lenient "non-`1` is success" rule is deliberate in
//! WPF — preserving it keeps us forward-compatible with any future
//! success code the server decides to coin.
//!
//! # Sensitive data note
//!
//! The password is serialised into the JSON body via serde, which
//! allocates a `String` / `Vec<u8>` that neither we nor `reqwest` can
//! zero on drop. Zeroising the **request body** is a larger design
//! change (custom serde adapter + intercepting reqwest's internal
//! buffer) that we explicitly defer to a later pass; the zeroise-on-drop
//! of [`Credentials`] itself
//! still prevents the plaintext from lingering on the caller's stack
//! after the call returns.

use serde::{Deserialize, Serialize};

use super::{
    deserialize_jtoken_to_string, ensure_success, login_post, message_demands_recaptcha,
    parse_step_json,
};
use crate::services::beanfun::{BeanfunClient, Credentials, LoginError};

/// Result of an `AccountLogin` POST on the happy / reCAPTCHA axis. The
/// advance-check and server-message outcomes still travel the `Err`
/// channel via [`LoginError`] (see [`classify_outcome`]).
#[derive(Debug, PartialEq, Eq)]
pub enum AccountLoginOutcome {
    /// Credentials accepted — proceed to the completion tail.
    Success,
    /// The server demands a reCAPTCHA token for this attempt. The caller
    /// solves the widget on beanfun's origin and retries with the token.
    RecaptchaRequired,
}

#[derive(Serialize)]
struct AccountLoginRequest<'a> {
    #[serde(rename = "Account")]
    account: &'a str,
    #[serde(rename = "Pasw")]
    password: &'a str,
    /// Always `false` — WPF hard-codes it. `IsMobile=true` is used by
    /// the mobile app flavour of the API and is out of scope here.
    #[serde(rename = "IsMobile")]
    is_mobile: bool,
    #[serde(rename = "Captcha")]
    captcha: &'a str,
    #[serde(rename = "__RequestVerificationToken")]
    verification_token: &'a str,
}

/// Deserialised view of the three response fields WPF reads via
/// `JToken.ToString()` (L97-99). All three are coerced from whatever
/// JSON scalar the server sends (string / integer / float / bool)
/// into `Option<String>` by [`deserialize_jtoken_to_string`] — see
/// its docblock for the parity rationale and the full scalar → string
/// coercion table.
#[derive(Deserialize)]
struct AccountLoginResponse {
    #[serde(
        rename = "ResultCode",
        default,
        deserialize_with = "deserialize_jtoken_to_string"
    )]
    result_code: Option<String>,
    #[serde(
        rename = "Result",
        default,
        deserialize_with = "deserialize_jtoken_to_string"
    )]
    result: Option<String>,
    #[serde(
        rename = "ResultMessage",
        default,
        deserialize_with = "deserialize_jtoken_to_string"
    )]
    result_message: Option<String>,
    /// reCAPTCHA demand for this attempt (token-replay, issue #313/#315/#318).
    /// Absent → `false` (unchanged behaviour). Checked *before*
    /// [`classify_outcome`] so a reCAPTCHA gate is never mis-read as an
    /// advance-check / server-message outcome.
    #[serde(rename = "IsRecaptcha", default)]
    is_recaptcha: bool,
    #[serde(rename = "ResultData")]
    result_data: Option<AccountLoginResultData>,
}

#[derive(Deserialize, Default)]
struct AccountLoginResultData {
    #[serde(rename = "IsRecaptcha", default)]
    is_recaptcha: bool,
}

/// POST credentials to `AccountLogin`.
///
/// `captcha` is the reCAPTCHA token to replay — `""` on the empty-first
/// attempt, or a solved-on-origin token on a reCAPTCHA retry.
///
/// Maps the server-side outcomes to:
/// - `Ok(AccountLoginOutcome::Success)` for the happy path,
/// - `Ok(AccountLoginOutcome::RecaptchaRequired)` when the server demands a
///   reCAPTCHA token (checked before the classic truth table),
/// - [`LoginError::AdvanceCheckRequired`] (with or without an external
///   verification URL) for the two advance-check branches,
/// - [`LoginError::ServerMessage`] for anything else, with the exact
///   `ResultMessage` surfaced so the UI can show the Chinese text as-is.
pub async fn account_login(
    client: &BeanfunClient,
    skey: &str,
    creds: &Credentials,
    captcha: &str,
    verification_token: &str,
    index_url: &str,
) -> Result<AccountLoginOutcome, LoginError> {
    let url = client.login_url_with_skey("Login/AccountLogin", skey)?;
    let body = AccountLoginRequest {
        account: &creds.account,
        password: &creds.password,
        is_mobile: false,
        captcha,
        verification_token,
    };

    // Send the body with `Content-Type: application/json; charset=utf-8`
    // (matching beanfun's own login page + the MapleLink client). reqwest's
    // `.json()` emits a bare `application/json` (no charset); that mismatch
    // from the real page's fetch is a bot-tell that bumps the reCAPTCHA score.
    // Build + serialize manually so the charset sticks.
    let body_bytes = serde_json::to_vec(&body).expect("AccountLoginRequest serializes");
    let rb = login_post(client, url, verification_token, index_url).body(body_bytes);
    let resp = rb.send().await?;

    ensure_success(&resp, "AccountLogin")?;
    let text = client.bounded_text(resp).await?;
    let parsed: AccountLoginResponse = parse_step_json(&text, "AccountLogin")?;

    // Empty-first escalation. A reCAPTCHA demand takes precedence over the
    // ResultCode/Result truth table — BUT only when the login actually
    // FAILED, and the server either asks for the "我不是機器人" check or sets
    // the `IsRecaptcha` flag on an empty-first probe (no token sent yet).
    //
    // The `step_failed` gate removes the useless pre-password reCAPTCHA: on
    // `ResultCode` 1 (success / advance-check) or 2 (lock / advance-check-with-
    // URL) the server accepted the attempt, and a lingering `IsRecaptcha` flag
    // there is only the
    // session-level advisory (mirroring `InitLogin`). Popping a widget for it
    // is the useless pre-password reCAPTCHA. MapleLink guards this the same
    // way — it only considers reCAPTCHA in its `ResultCode` `_ =>` (non-1/2)
    // arm. The flag can also linger alongside a real error message *after* we
    // already replayed a token (e.g. `資料驗證錯誤次數已達上限` — the ~15-min
    // IP lock, task spec §8); treating that as "needs reCAPTCHA" is exactly
    // what looped #313/#315/#318, so we fall through to surface the error.
    let msg = parsed.result_message.as_deref().unwrap_or_default();
    let flag = parsed.is_recaptcha
        || parsed
            .result_data
            .as_ref()
            .map(|d| d.is_recaptcha)
            .unwrap_or(false);
    let step_failed = !matches!(parsed.result_code.as_deref(), Some("1") | Some("2"));
    let recaptcha = step_failed && (message_demands_recaptcha(msg) || (flag && captcha.is_empty()));

    // Diagnostic (issues #313/#315/#318): the exact server verdict is the
    // only way to tell "token rejected → re-challenge" apart from a real
    // advance-check when the reCAPTCHA loop persists on a live account.
    // `account_id` is non-secret; the captcha token itself is never logged.
    tracing::info!(
        step = "AccountLogin.Verdict",
        result_code = parsed
            .result_code
            .as_deref()
            .and_then(|v| v.parse::<i32>().ok()),
        result = parsed.result.as_deref().and_then(|v| v.parse::<i32>().ok()),
        is_recaptcha_top = parsed.is_recaptcha,
        is_recaptcha_nested = parsed
            .result_data
            .as_ref()
            .map(|d| d.is_recaptcha)
            .unwrap_or(false),
        captcha_sent = !captcha.is_empty(),
        "AccountLogin server response classified"
    );

    if recaptcha {
        return Ok(AccountLoginOutcome::RecaptchaRequired);
    }

    let outcome = classify_outcome(
        parsed.result_code.as_deref().unwrap_or_default(),
        parsed.result.as_deref().unwrap_or_default(),
        parsed.result_message.unwrap_or_default(),
    );
    match outcome {
        Err(LoginError::AdvanceCheckRequired { url: Some(target) }) => {
            let url = crate::services::beanfun::verify::advance_url(client, Some(&target))?;
            Err(LoginError::AdvanceCheckRequired {
                url: Some(url.into()),
            })
        }
        other => other.map(|()| AccountLoginOutcome::Success),
    }
}

/// Pure mapping from response fields to a `Result`. Kept in its own
/// function so the table above can be unit-tested without spinning up a
/// mock HTTP server.
///
/// The arm ordering is load-bearing: `("1", "1")` must match **before**
/// the `("1", _)` success arm, otherwise we'd short-circuit advance-check
/// into success.
fn classify_outcome(
    result_code: &str,
    result: &str,
    result_message: String,
) -> Result<(), LoginError> {
    match (result_code, result) {
        // WPF L103-107: only the literal string `"1"` triggers advance
        // check inside the `ResultCode == "1"` branch.
        ("1", "1") => Err(LoginError::AdvanceCheckRequired { url: None }),
        // WPF L101-180: every other `Result` value (`"0"`, `""`, `"2"`,
        // missing field, …) is success. The wildcard here is deliberate
        // and mirrors the reference implementation — narrowing it would
        // reject valid responses the server could start returning.
        ("1", _) => Ok(()),
        ("2", _) => {
            // Keep the structured URL separate from any display message
            // or trailing error code. Never parse a formatted UI error.
            let url = result_message
                .split_whitespace()
                .next()
                .filter(|s| {
                    let path = s.split('?').next().unwrap_or_default();
                    path.contains('/')
                        || path.eq_ignore_ascii_case("AdvanceCheck.aspx")
                        || s.starts_with('?')
                })
                .map(str::to_owned);
            Err(LoginError::AdvanceCheckRequired { url })
        }
        _ => Err(LoginError::ServerMessage(result_message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;

    #[test]
    fn result_code_1_result_0_returns_ok() {
        assert!(classify_outcome("1", "0", String::new()).is_ok());
    }

    #[test]
    fn result_code_1_empty_result_returns_ok() {
        // WPF treats missing/empty `Result` as success when
        // `ResultCode == "1"`; we must match that leniency so we don't
        // spuriously reject a future server variant.
        assert!(classify_outcome("1", "", String::new()).is_ok());
    }

    #[test]
    fn result_code_1_unknown_result_returns_ok() {
        // Future-proofing: any non-`"1"` Result under ResultCode=1 is
        // success per WPF. A new `"2"` code should NOT surface as
        // ServerMessage.
        assert!(classify_outcome("1", "2", "ignored".into()).is_ok());
    }

    #[test]
    fn result_code_1_result_1_means_advance_check_without_url() {
        assert_matches!(
            classify_outcome("1", "1", "ignored".into()),
            Err(LoginError::AdvanceCheckRequired { url: None })
        );
    }

    #[test]
    fn result_code_2_with_http_url_is_preserved() {
        assert_matches!(
            classify_outcome("2", "", "https://verify.example/c".into()),
            Err(LoginError::AdvanceCheckRequired { url: Some(u) }) if u == "https://verify.example/c"
        );
    }

    #[test]
    fn result_code_2_with_non_http_message_drops_the_url() {
        assert_matches!(
            classify_outcome("2", "", "nope".into()),
            Err(LoginError::AdvanceCheckRequired { url: None })
        );
    }

    #[test]
    fn any_other_result_code_surfaces_server_message() {
        assert_matches!(
            classify_outcome("-1", "", "帳號或密碼錯誤".into()),
            Err(LoginError::ServerMessage(m)) if m == "帳號或密碼錯誤"
        );
    }

    /// WPF-parity regression pin: Beanfun has been observed to return
    /// `ResultCode` / `Result` as **integers** rather than strings
    /// (e.g. `"ResultCode": 1` not `"ResultCode": "1"`). Before the
    /// P3 JToken-parity fix this produced
    /// `JSON parse error: invalid type: integer '1', expected a
    /// string`; the coercion helper must let this body through and
    /// preserve the downstream `classify_outcome` branch.
    #[test]
    fn all_integer_response_parses_and_maps_to_success() {
        let body = r#"{"ResultCode":1,"Result":0,"ResultMessage":"ok"}"#;
        let parsed: AccountLoginResponse = serde_json::from_str(body).expect("valid JSON");
        assert_eq!(parsed.result_code.as_deref(), Some("1"));
        assert_eq!(parsed.result.as_deref(), Some("0"));
        assert_eq!(parsed.result_message.as_deref(), Some("ok"));
        // End-to-end sanity: plug into `classify_outcome` the way
        // `account_login` does at runtime and confirm the
        // `("1", non-"1")` success branch still matches.
        assert!(classify_outcome(
            parsed.result_code.as_deref().unwrap_or_default(),
            parsed.result.as_deref().unwrap_or_default(),
            parsed.result_message.unwrap_or_default(),
        )
        .is_ok());
    }

    /// Mixed integer / string shape — verifies each field is coerced
    /// independently (no "all strings or all integers" assumption in
    /// the helper).
    #[test]
    fn mixed_integer_and_string_fields_all_parse() {
        let body = r#"{"ResultCode":"2","Result":0,"ResultMessage":"https://verify.example/c"}"#;
        let parsed: AccountLoginResponse = serde_json::from_str(body).expect("valid JSON");
        assert_matches!(
            classify_outcome(
                parsed.result_code.as_deref().unwrap_or_default(),
                parsed.result.as_deref().unwrap_or_default(),
                parsed.result_message.unwrap_or_default(),
            ),
            Err(LoginError::AdvanceCheckRequired { url: Some(u) }) if u == "https://verify.example/c"
        );
    }

    /// Backwards compatibility: the all-string shape that existed
    /// before the parity fix must continue to parse unchanged.
    #[test]
    fn legacy_all_string_response_still_parses() {
        let body = r#"{"ResultCode":"1","Result":"0","ResultMessage":""}"#;
        let parsed: AccountLoginResponse = serde_json::from_str(body).expect("valid JSON");
        assert_eq!(parsed.result_code.as_deref(), Some("1"));
        assert_eq!(parsed.result.as_deref(), Some("0"));
        assert_eq!(parsed.result_message.as_deref(), Some(""));
    }

    /// Recognition of a reCAPTCHA gate the way `account_login` does it at
    /// runtime: only when the login FAILED (`ResultCode` not 1/2) *and* the
    /// server asks for the "我不是機器人" check, or sets the `IsRecaptcha`
    /// flag on an empty-first probe (`captcha_empty`).
    fn is_recaptcha_gate(body: &str, captcha_empty: bool) -> bool {
        let p: AccountLoginResponse = serde_json::from_str(body).expect("valid JSON");
        let msg = p.result_message.as_deref().unwrap_or_default();
        let flag = p.is_recaptcha
            || p.result_data
                .as_ref()
                .map(|d| d.is_recaptcha)
                .unwrap_or(false);
        let step_failed = !matches!(p.result_code.as_deref(), Some("1") | Some("2"));
        step_failed && (message_demands_recaptcha(msg) || (flag && captcha_empty))
    }

    #[test]
    fn empty_first_is_recaptcha_flag_escalates_only_on_failure() {
        // No token yet + IsRecaptcha on a FAILED login (ResultCode 0) →
        // open the widget.
        assert!(is_recaptcha_gate(
            r#"{"IsRecaptcha":true,"ResultCode":"0"}"#,
            true
        ));
        assert!(is_recaptcha_gate(
            r#"{"ResultData":{"IsRecaptcha":true},"ResultCode":"0"}"#,
            true
        ));
        // The SAME flag on a ResultCode 1 success must NOT escalate —
        // that is the useless pre-password reCAPTCHA.
        assert!(!is_recaptcha_gate(
            r#"{"IsRecaptcha":true,"ResultCode":"1"}"#,
            true
        ));
    }

    #[test]
    fn robot_message_escalates_only_on_failure() {
        // A 機器人 prompt on a failed login escalates …
        assert!(is_recaptcha_gate(
            r#"{"ResultCode":"0","ResultMessage":"請點選「我不是機器人」"}"#,
            false
        ));
        // … but not when ResultCode says the server accepted the attempt.
        assert!(!is_recaptcha_gate(
            r#"{"ResultCode":"1","ResultMessage":"請點選「我不是機器人」"}"#,
            false
        ));
    }

    /// The #313/#315/#318 loop fix: a lingering `IsRecaptcha` flag next to a
    /// real error (the ~15-min IP lock) AFTER a token was already replayed
    /// must NOT re-trigger reCAPTCHA — it surfaces as a server message.
    #[test]
    fn lock_message_with_flag_after_token_is_not_a_recaptcha_gate() {
        let body = r#"{"ResultCode":"0","Result":"0","ResultData":{"IsRecaptcha":true},"ResultMessage":"資料驗證錯誤次數已達上限，請於15分鐘後再重新登入驗證。"}"#;
        // captcha_empty = false (we already sent a solved token).
        assert!(!is_recaptcha_gate(body, false));
        // And the classic table surfaces the lock text to the user.
        let p: AccountLoginResponse = serde_json::from_str(body).expect("valid JSON");
        assert_matches!(
            classify_outcome(
                p.result_code.as_deref().unwrap_or_default(),
                p.result.as_deref().unwrap_or_default(),
                p.result_message.unwrap_or_default(),
            ),
            Err(LoginError::ServerMessage(m)) if m.contains("已達上限")
        );
    }

    #[test]
    fn ordinary_success_is_not_a_recaptcha_gate() {
        assert!(!is_recaptcha_gate(
            r#"{"ResultCode":"1","Result":"0"}"#,
            true
        ));
    }
}
