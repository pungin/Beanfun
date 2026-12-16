//! Finish a TW sign-in on the portal. The shared jar processes Set-Cookie
//! even on a 302, including domain, path, expiry and Secure restrictions.

use reqwest::{header, Response};
use url::Url;

use super::{ensure_success, portal_tokens, read_bfwebtoken_from_jar, redirect_target};
use crate::core::parser::HiddenInput;
use crate::services::beanfun::{BeanfunClient, LoginError};

pub(super) fn fresh_token(
    client: &BeanfunClient,
    previous: &[String],
) -> Result<String, LoginError> {
    read_bfwebtoken_from_jar(client)
        .filter(|token| !previous.contains(token))
        .ok_or(LoginError::MissingWebToken)
}

fn portal_target(client: &BeanfunClient, response: &Response) -> Result<Url, LoginError> {
    let next = redirect_target(response)?;
    if !client.config().endpoints.is_portal_landing(&next) {
        return Err(LoginError::InvalidUrl(
            "unexpected TW portal redirect".into(),
        ));
    }
    Ok(next)
}

/// Only follow known portal pages. Never forward a login payload or a
/// session-key-bearing Referer across origins.
pub(super) async fn follow_portal_redirects(
    client: &BeanfunClient,
    mut response: Response,
) -> Result<(), LoginError> {
    for _ in 0..5 {
        if !response.status().is_redirection() {
            ensure_success(&response, "TW portal")?;
            return Ok(());
        }
        let next = portal_target(client, &response)?;
        response = client.http_no_redirect().get(next).send().await?;
    }
    Err(LoginError::InvalidUrl(
        "too many TW portal redirects".into(),
    ))
}

/// Both TW return forms originate on the login host and submit to the portal.
pub(super) async fn post_portal_form(
    client: &BeanfunClient,
    form: &[HiddenInput],
) -> Result<Response, LoginError> {
    let url = client.portal_url("beanfun_block/bflogin/return.aspx")?;
    let login = &client.config().endpoints.login_base;
    let resp = client
        .http_no_redirect()
        .post(url)
        .header(header::ORIGIN, login.origin().ascii_serialization())
        .header(header::REFERER, login.as_str())
        .form(form)
        .send()
        .await?;

    Ok(resp)
}

/// Submit the initial form once. QR login completes in a separate request.
pub(super) async fn submit_return_form(
    client: &BeanfunClient,
    form: &[HiddenInput],
) -> Result<Url, LoginError> {
    let resp = post_portal_form(client, form).await?;
    if resp.status().is_redirection() {
        portal_target(client, &resp)?;
    } else {
        ensure_success(&resp, "return.aspx")?;
    }
    Ok(resp.url().clone())
}

pub async fn post_return_aspx(
    client: &BeanfunClient,
    form: &[HiddenInput],
) -> Result<String, LoginError> {
    let previous = portal_tokens(client);
    let url = submit_return_form(client, form).await?;

    // The regular flow normally stops on the first 302. If the portal has
    // not issued a cookie yet, allow its session endpoint to finalize it.
    if previous.is_empty() && portal_tokens(client).is_empty() {
        let echo =
            client.portal_url("beanfun_block/generic_handlers/echo_token.ashx?webtoken=1")?;
        let reply = client
            .http_no_redirect()
            .get(echo)
            .header(header::REFERER, url.as_str())
            .send()
            .await?;
        if !reply.status().is_success() {
            return Err(LoginError::MissingWebToken);
        }
    }
    fresh_token(client, &previous)
}
