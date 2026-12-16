//! Step 2 of the TW Regular flow: `POST Login/CheckAccountType`.
//!
//! The server uses this call to decide whether a captcha challenge is
//! required for the following [`account_login`](super::account_login())
//! step. On the non-reCAPTCHA path we forward whatever captcha token the
//! server returns (empty string when not required) verbatim into the next
//! payload — same as WPF `TwRegularLogin` L57-78.
//!
//! # reCAPTCHA (issue #313 / #315 / #318 — token-replay)
//!
//! As of 2026-06 the server can gate this POST behind a Google reCAPTCHA
//! Enterprise challenge. Rather than probing `Login/InitLogin` up front,
//! we follow an **empty-first** strategy (task spec §1): send an empty
//! `Captcha` token and inspect the response.
//!
//! A reCAPTCHA demand only counts when the step **actually failed**
//! (`ResultCode != 1`). beanfun echoes `ResultData.IsRecaptcha == true` as
//! a *session-level advisory* (mirroring `InitLogin`'s risk verdict) even on
//! a `ResultCode == 1` success — its own login page never reads that field
//! on `CheckAccountType`, it only checks `ResultCode`. Popping a widget on
//! that advisory is the "useless pre-password reCAPTCHA": the account
//! check already succeeded, so we forward the server captcha and proceed.
//! MapleLink guards this the same way with its `result_code != 1` check.
//!
//! When the step *fails* and the server signals a token is required —
//! `ResultData.IsRecaptcha == true` or a "機器人"/"我不是機器人" message —
//! we surface [`CheckAccountOutcome::RecaptchaRequired`] so the caller can
//! solve the widget on beanfun's own origin and **retry this same step**
//! with the solved token (which is passed back in via `captcha_token`).

use serde::{Deserialize, Serialize};

use super::{
    deserialize_jtoken_to_string, ensure_success, login_post, message_demands_recaptcha,
    parse_step_json,
};
use crate::services::beanfun::{BeanfunClient, LoginError};

/// JSON body of the `CheckAccountType` POST.
///
/// Mirrors the JObject WPF builds at L58-63. Borrows all fields so we can
/// construct the struct without cloning the caller's strings.
#[derive(Serialize)]
struct CheckAccountTypeRequest<'a> {
    #[serde(rename = "Account")]
    account: &'a str,
    /// The reCAPTCHA token to replay. Empty on the first (empty-first)
    /// attempt; a solved-on-origin token on a reCAPTCHA retry.
    #[serde(rename = "Captcha")]
    captcha: &'a str,
    #[serde(rename = "__RequestVerificationToken")]
    verification_token: &'a str,
}

/// Relevant subset of the JSON response. The server returns a larger
/// envelope (ResultCode / Message / etc.); we read `ResultData.Captcha`
/// (server-provided passthrough token) and the reCAPTCHA signals.
#[derive(Deserialize)]
struct CheckAccountTypeResponse {
    /// beanfun's success/failure code. `"1"` == success (the account check
    /// passed); anything else is a failure. Read via the shared JToken-style
    /// coercion because the server sends it as either an integer or a string.
    #[serde(
        rename = "ResultCode",
        default,
        deserialize_with = "deserialize_jtoken_to_string"
    )]
    result_code: Option<String>,
    #[serde(
        rename = "Message",
        default,
        deserialize_with = "deserialize_jtoken_to_string"
    )]
    message: Option<String>,
    #[serde(
        rename = "ResultMessage",
        default,
        deserialize_with = "deserialize_jtoken_to_string"
    )]
    result_message: Option<String>,
    #[serde(rename = "IsRecaptcha", default)]
    is_recaptcha: bool,
    #[serde(rename = "ResultData")]
    result_data: Option<CheckAccountTypeData>,
}

#[derive(Deserialize, Default)]
struct CheckAccountTypeData {
    /// WPF reads this via `JToken.ToString() ?? ""` (L77) — the
    /// server has been observed to send this as either a string or
    /// a (zero-valued) integer, so we use the shared JToken-style
    /// coercion helper. See [`deserialize_jtoken_to_string`] for the
    /// full rationale.
    #[serde(
        rename = "Captcha",
        default,
        deserialize_with = "deserialize_jtoken_to_string"
    )]
    captcha: Option<String>,
    /// `true` when the server requires a reCAPTCHA token on this call
    /// for the current attempt. Absent → `false` (unchanged behaviour).
    #[serde(rename = "IsRecaptcha", default)]
    is_recaptcha: bool,
}

/// Result of a `CheckAccountType` POST.
#[derive(Debug, PartialEq, Eq)]
pub enum CheckAccountOutcome {
    /// The step succeeded; the (possibly empty) server-provided captcha
    /// token is forwarded verbatim into the following `AccountLogin`.
    Proceed { server_captcha: String },
    /// The server demands a reCAPTCHA token. The caller solves the widget
    /// on beanfun's origin and retries this step with the solved token.
    RecaptchaRequired,
}

/// POST the CheckAccountType request.
///
/// `captcha_token` is the reCAPTCHA token to replay — pass `""` on the
/// empty-first attempt, or a solved-on-origin token when retrying after a
/// [`CheckAccountOutcome::RecaptchaRequired`].
///
/// `index_url` is used as `Referer`; supply the [`super::LoginIndex::index_url`]
/// produced by the preceding [`super::get_login_index`] call verbatim.
pub async fn check_account_type(
    client: &BeanfunClient,
    skey: &str,
    account: &str,
    captcha_token: &str,
    verification_token: &str,
    index_url: &str,
) -> Result<CheckAccountOutcome, LoginError> {
    let url = client.login_url_with_skey("Login/CheckAccountType", skey)?;
    let body = CheckAccountTypeRequest {
        account,
        captcha: captcha_token,
        verification_token,
    };

    // `Content-Type: application/json; charset=utf-8` to match beanfun's own
    // login page + MapleLink (reqwest's `.json()` omits the charset — a
    // bot-tell). See `account_login` for the full rationale.
    let body_bytes = serde_json::to_vec(&body).expect("CheckAccountTypeRequest serializes");
    let rb = login_post(client, url, verification_token, index_url).body(body_bytes);
    let resp = rb.send().await?;

    ensure_success(&resp, "CheckAccountType")?;
    let text = client.bounded_text(resp).await?;

    // Refuse to submit a password after an HTML block page or invalid response.
    let parsed: CheckAccountTypeResponse = parse_step_json(&text, "CheckAccountType")?;

    classify_check_response(parsed, captcha_token.is_empty())
}

fn classify_check_response(
    response: CheckAccountTypeResponse,
    captcha_empty: bool,
) -> Result<CheckAccountOutcome, LoginError> {
    let data = response.result_data.unwrap_or_default();
    if response.result_code.as_deref() == Some("1") {
        return Ok(CheckAccountOutcome::Proceed {
            server_captcha: data.captcha.unwrap_or_default(),
        });
    }

    let message = response
        .result_message
        .filter(|s| !s.is_empty())
        .or(response.message)
        .unwrap_or_default();
    if message_demands_recaptcha(&message)
        || (captcha_empty && (response.is_recaptcha || data.is_recaptcha))
    {
        return Ok(CheckAccountOutcome::RecaptchaRequired);
    }
    if message.is_empty() {
        return Err(LoginError::Unknown(
            "CheckAccountType did not confirm the account".into(),
        ));
    }
    Err(LoginError::ServerMessage(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: &str) -> CheckAccountOutcome {
        classify_check_response(serde_json::from_str(body).expect("valid JSON"), true).unwrap()
    }

    /// Reach into the private DTO to assert the JToken coercion
    /// actually fires for this call site — belt-and-braces on top of
    /// the helper-level unit tests in `login/mod.rs`.
    #[test]
    fn captcha_integer_response_parses_via_jtoken_coercion() {
        assert_eq!(
            parse(r#"{"ResultCode":1,"ResultData":{"Captcha":0}}"#),
            CheckAccountOutcome::Proceed {
                server_captcha: "0".to_owned()
            }
        );
    }

    #[test]
    fn captcha_string_response_still_parses() {
        assert_eq!(
            parse(r#"{"ResultCode":1,"ResultData":{"Captcha":"TOKEN"}}"#),
            CheckAccountOutcome::Proceed {
                server_captcha: "TOKEN".to_owned()
            }
        );
    }

    #[test]
    fn captcha_null_response_yields_empty_proceed() {
        assert_eq!(
            parse(r#"{"ResultCode":1,"ResultData":{"Captcha":null}}"#),
            CheckAccountOutcome::Proceed {
                server_captcha: String::new()
            }
        );
    }

    #[test]
    fn missing_result_data_yields_empty_proceed() {
        assert_eq!(
            parse(r#"{"ResultCode":"1"}"#),
            CheckAccountOutcome::Proceed {
                server_captcha: String::new()
            }
        );
    }

    #[test]
    fn is_recaptcha_flag_on_failure_demands_recaptcha() {
        // The genuine gate: the account check FAILED (ResultCode 0) and the
        // server flagged IsRecaptcha on our empty-first probe.
        assert_eq!(
            parse(r#"{"ResultCode":0,"ResultData":{"IsRecaptcha":true}}"#),
            CheckAccountOutcome::RecaptchaRequired
        );
    }

    #[test]
    fn is_recaptcha_flag_on_success_is_the_useless_pre_password_widget() {
        // ResultCode 1 means the account check succeeded. A lingering
        // IsRecaptcha advisory must NOT pop a widget — we forward the (here
        // empty) server captcha and proceed straight to AccountLogin.
        assert_eq!(
            parse(r#"{"ResultCode":1,"ResultData":{"IsRecaptcha":true,"Captcha":"srv"}}"#),
            CheckAccountOutcome::Proceed {
                server_captcha: "srv".to_owned()
            }
        );
    }

    #[test]
    fn robot_message_on_failure_demands_recaptcha() {
        // Even without the flag, a 機器人 message on a failed check escalates.
        assert_eq!(
            parse(
                r#"{"ResultCode":0,"Message":"請點選「我不是機器人」","ResultData":{"Captcha":""}}"#
            ),
            CheckAccountOutcome::RecaptchaRequired
        );
    }

    #[test]
    fn lingering_flag_after_token_does_not_loop() {
        let response = serde_json::from_str(
            r#"{"ResultCode":0,"Message":"資料驗證錯誤","ResultData":{"IsRecaptcha":true,"Captcha":"X"}}"#,
        ).unwrap();
        assert!(matches!(
            classify_check_response(response, false),
            Err(LoginError::ServerMessage(_))
        ));
    }

    #[test]
    fn result_message_and_top_level_flag_can_request_recaptcha() {
        for body in [
            r#"{"ResultCode":0,"ResultMessage":"請點選「我不是機器人」"}"#,
            r#"{"ResultCode":0,"IsRecaptcha":true}"#,
        ] {
            assert_eq!(parse(body), CheckAccountOutcome::RecaptchaRequired);
        }
    }
}
