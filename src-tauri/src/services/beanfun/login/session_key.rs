//! Obtain the portal session key (`pSKey` on TW, OTP1 span on HK).
//!
//! Both regions kick off the same way: hit
//! `…/beanfun_block/bflogin/default.aspx?service=999999_T0` on the portal
//! host. The ways they surface the key differ:
//!
//! | Region | Where the key lives                                                   |
//! |--------|-----------------------------------------------------------------------|
//! | TW     | Check-in redirect query, before the final JavaScript handoff           |
//! | HK     | `<span id="ctl00_ContentPlaceHolder1_lblOtp1">…</span>` in the body    |
//!
//! WPF reference: `Beanfun/Tools/BeanfunClient.Login.cs::GetSessionkey`
//! (L702-743).

use std::sync::OnceLock;

use regex::Regex;

use reqwest::header;
use url::Url;

use super::redirect_target;
use crate::services::beanfun::client::same_origin;
use crate::services::beanfun::{BeanfunClient, LoginError, LoginRegion};

/// Region-aware session-key retrieval. Delegates to the TW or HK helper
/// based on `client.config().region`.
pub async fn get_session_key(client: &BeanfunClient) -> Result<String, LoginError> {
    match client.config().region {
        LoginRegion::TW => get_session_key_tw(client).await,
        LoginRegion::HK => get_session_key_hk(client).await,
    }
}

/// Check-in may finish with JavaScript on the identity host. Visit the
/// intermediate pages for their cookies, but let the caller load Login/Index
/// exactly once, with the key recovered from the redirect chain.
async fn get_session_key_tw(client: &BeanfunClient) -> Result<String, LoginError> {
    let endpoints = &client.config().endpoints;
    let mut url = portal_default_url(client)?;
    let mut key = None;
    for _ in 0..5 {
        let resp = client
            .http_no_redirect()
            .get(url.clone())
            .header(header::ACCEPT, "text/html")
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await?;
        if !resp.status().is_redirection() {
            if resp.status().is_success() && same_origin(&url, &endpoints.newlogin_base) {
                client.bounded_text(resp).await?;
                return key.ok_or(LoginError::MissingSessionKey);
            }
            break;
        }
        url = redirect_target(&resp)?;
        let is_index = endpoints.is_login_index(&url);
        if !is_index
            && !(same_origin(&url, &endpoints.newlogin_base)
                && matches!(
                    url.path().to_ascii_lowercase().as_str(),
                    "/checkin.aspx" | "/checkin_step2.aspx" | "/login/id-pass.aspx"
                ))
        {
            return Err(LoginError::InvalidUrl(
                "unexpected TW check-in redirect".into(),
            ));
        }
        if let Some(next) = session_key_from_url(&url) {
            key = Some(next);
        }
        if is_index {
            return key.ok_or(LoginError::MissingSessionKey);
        }
    }
    Err(LoginError::MissingSessionKey)
}

/// HK: the default.aspx response body itself contains an OTP1 span whose
/// text **is** the session key. No redirect chasing required.
async fn get_session_key_hk(client: &BeanfunClient) -> Result<String, LoginError> {
    let url = portal_default_url(client)?;
    let resp = client.http().get(url).send().await?;
    let final_url = resp.url().clone();
    let body = client.bounded_text(resp).await?;

    if body.is_empty() {
        return Err(LoginError::EmptyResponse);
    }

    // Strategy 1: extract from the redirect URL's `otp1=` parameter.
    if let Some(key) = session_key_from_hk_url(final_url.as_str()) {
        return Ok(key);
    }

    // Strategy 2 (legacy): extract from the body's OTP1 span.
    if let Some(key) = session_key_from_hk_body(&body) {
        return Ok(key);
    }

    tracing::warn!(
        step = "GetSessionKey",
        region = ?LoginRegion::HK,
        body_len = body.len(),
        "OTP1 span regex did not match the response body"
    );
    Err(LoginError::MissingSessionKey)
}

// -----------------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------------

/// Build the `beanfun_block/bflogin/default.aspx?service=999999_T0` URL on
/// the portal host. Factored out so TW / HK share the exact same path.
fn portal_default_url(client: &BeanfunClient) -> Result<url::Url, LoginError> {
    client
        .config()
        .endpoints
        .portal_base
        .join("beanfun_block/bflogin/default.aspx?service=999999_T0")
        .map_err(|e| LoginError::InvalidUrl(format!("default.aspx URL join failed: {e}")))
}

fn session_key_from_url(url: &Url) -> Option<String> {
    url.query_pairs().find_map(|(name, value)| {
        ((name.eq_ignore_ascii_case("pSKey") || name.eq_ignore_ascii_case("skey"))
            && !value.is_empty())
        .then(|| value.into_owned())
    })
}

/// Extract the session key from an HK redirect URL's `otp1` query parameter.
///
/// The HK portal now redirects `default.aspx?service=999999_T0` to
/// `loginform_newBF.aspx?otp1={skey}&pageFlag=0` on `login.hk.beanfun.com`.
fn session_key_from_hk_url(url: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re =
        RE.get_or_init(|| Regex::new(r"[?&]otp1=([^&]+)").expect("HK otp1 URL regex must compile"));
    re.captures(url)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
}

/// Extract the session key value from an HK portal response body.
///
/// Tries the WPF-era pattern first (`ctl00_ContentPlaceHolder1_lblOtp1`),
/// then falls back to a broader `lblOtp1` match in case the ASP.NET
/// control hierarchy changed.
fn session_key_from_hk_body(body: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"<span id="ctl00_ContentPlaceHolder1_lblOtp1">(.*?)</span>"#)
            .expect("HK OTP1 span regex must compile")
    });
    if let Some(caps) = re.captures(body) {
        return caps.get(1).map(|m| m.as_str().to_owned());
    }

    // Fallback: broader match for any span containing lblOtp1
    static RE_FALLBACK: OnceLock<Regex> = OnceLock::new();
    let re2 = RE_FALLBACK.get_or_init(|| {
        Regex::new(r#"<span[^>]+id="[^"]*lblOtp1[^"]*"[^>]*>(.*?)</span>"#)
            .expect("HK OTP1 fallback regex must compile")
    });
    re2.captures(body)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    //! Unit tests here are **pure** — they cover the regex helpers only.
    //! End-to-end wiremock tests live in `tests/session_key.rs` so they
    //! can share a common runtime setup across chunks.

    use super::*;

    #[test]
    fn only_exact_tw_query_keys_are_decoded_once() {
        let extract = |query: &str| {
            let mut url = crate::services::beanfun::Endpoints::tw().newlogin_base;
            url.set_query(Some(query));
            session_key_from_url(&url)
        };
        for key in ["pSKey", "skey", "SKEY", "pskey"] {
            assert_eq!(
                extract(&format!("a=b&{key}=A%2BB%26C&next=1")).as_deref(),
                Some("A+B&C")
            );
        }
        for query in ["otherSKey=bad", "pKey=bad", "next=?pSKey=bad", "skey="] {
            assert_eq!(extract(query), None);
        }
    }

    #[test]
    fn hk_regex_extracts_inner_span_text() {
        let body = r#"<html><body><span id="ctl00_ContentPlaceHolder1_lblOtp1">HK_OTP1_VAL</span></body></html>"#;
        assert_eq!(
            session_key_from_hk_body(body).as_deref(),
            Some("HK_OTP1_VAL")
        );
    }

    #[test]
    fn hk_regex_returns_none_when_span_absent() {
        let body = "<html><body>no otp1 span here</body></html>";
        assert_eq!(session_key_from_hk_body(body), None);
    }

    #[test]
    fn hk_fallback_regex_matches_different_control_hierarchy() {
        // If ASP.NET changes the control hierarchy, the span id prefix
        // may differ but still contain "lblOtp1".
        let body = r#"<span id="MainContent_lblOtp1" class="otp">FALLBACK_VAL</span>"#;
        assert_eq!(
            session_key_from_hk_body(body).as_deref(),
            Some("FALLBACK_VAL")
        );
    }

    #[test]
    fn hk_url_extracts_otp1_from_redirect() {
        let url = "https://login.hk.beanfun.com/loginform_newBF.aspx?otp1=ABC123&pageFlag=0";
        assert_eq!(session_key_from_hk_url(url).as_deref(), Some("ABC123"));
    }

    #[test]
    fn hk_url_returns_none_when_no_otp1() {
        let url = "https://login.hk.beanfun.com/loginform_newBF.aspx?pageFlag=0";
        assert_eq!(session_key_from_hk_url(url), None);
    }
}
