//! Complete an approved TW QR scan. After the QR handshake, SendLogin
//! can redirect directly to a portal page with a fresh token. Otherwise
//! preserve the two return.aspx POSTs used by WPF's QRCodeLogin and
//! LoginCompleted. The first submits the hidden form and may set no
//! cookie. The second uses AuthKey="OK" and supplies the final session.
//! The account ID is unknown until the subsequent GetAccounts call.

use reqwest::header;

use super::qr_init::QrLoginInit;
use super::return_aspx::submit_return_form;
use super::send_login::SendLoginOutcome;
use super::{ensure_success, login_completed, send_login};
use crate::services::beanfun::{BeanfunClient, LoginError, LoginRegion, Session};

/// `akey` sentinel WPF passes to `LoginCompleted` for the QR flow.
/// `QRCodeLogin` returns the literal string `"OK"` on success
/// (`BeanfunClient.Login.cs::QRCodeLogin` L600), and `Login(...)` then
/// forwards that as the `akey` argument to `LoginCompleted` (L774-782).
/// Surfacing the value as a named constant keeps the WPF reference
/// trivially greppable from both this module and `login_completed`.
const QR_LOGIN_COMPLETED_AKEY: &str = "OK";

/// `Accept` header value WPF's `QRCodeLogin` sends on the SendLogin
/// GET (L545). Differs from the TW Regular value (L124) by adding
/// `image/avif,image/webp,image/apng`. Surfaced as a constant so the
/// test in `tests/qr_finalize.rs` can assert on the exact byte
/// string sent on the wire.
const QR_SEND_LOGIN_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8";

/// Complete QR login using the same client and key as the scan.
pub async fn finalize_qr_login(
    client: &BeanfunClient,
    init: &QrLoginInit,
) -> Result<Session, LoginError> {
    if client.config().region != LoginRegion::TW {
        return Err(LoginError::QrUnsupportedRegion);
    }

    // Index-page URL is reused as Referer for both step 1 and step 2;
    // build once and pass `&str` to keep the call sites cheap.
    let index_url = client
        .login_url_with_skey("Login/Index", &init.skey)?
        .to_string();

    let previous = super::portal_tokens(client);
    qrlogin_handshake(client, &index_url).await?;

    let session = match send_login(client, &index_url, QR_SEND_LOGIN_ACCEPT).await? {
        SendLoginOutcome::Redirected { web_token } => Session::new(
            LoginRegion::TW,
            &init.skey,
            web_token,
            "",
            LoginRegion::TW.default_service_code(),
            LoginRegion::TW.default_service_region(),
        ),
        SendLoginOutcome::Form(form) => {
            // The intermediate POST may omit the cookie. Read the jar
            // after LoginCompleted has followed the final redirects.
            submit_return_form(client, &form).await?;
            login_completed(
                client,
                &init.skey,
                QR_LOGIN_COMPLETED_AKEY,
                "",
                LoginRegion::TW.default_service_code(),
                LoginRegion::TW.default_service_region(),
            )
            .await?
        }
    };
    if previous.contains(&session.web_token) {
        return Err(LoginError::MissingWebToken);
    }
    Ok(session)
}

/// Step 1 — `GET QRLogin/QRLogin`. Body intentionally discarded; the
/// point of the call is the session-state side effect (cookies + the
/// server-side handshake that step 2's SendLogin depends on).
///
/// Private helper kept inside `qr_finalize` because it has exactly
/// one caller. Splitting it out makes [`finalize_qr_login`] read like
/// the WPF method (handshake → SendLogin → return.aspx) and keeps
/// the per-step header set narrowly scoped.
async fn qrlogin_handshake(client: &BeanfunClient, index_url: &str) -> Result<(), LoginError> {
    let url = client.login_url("QRLogin/QRLogin")?;

    let resp = client
        .http_no_redirect()
        .get(url)
        .header(header::ACCEPT, "application/json, text/plain, */*")
        .header(header::REFERER, index_url)
        .send()
        .await?;

    ensure_success(&resp, "QRLogin/QRLogin")?;
    // WPF L541 only does `Debug.WriteLine(response)` — no parsing,
    // no field extraction, the body is discarded. We drop it on the
    // floor too (drained implicitly when `resp` goes out of scope).
    drop(resp);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lock the exact byte string we send on the wire for the
    /// SendLogin Accept header. WPF L545 — adding/removing tokens
    /// here would silently diverge from the reference implementation.
    #[test]
    fn qr_send_login_accept_matches_wpf_byte_for_byte() {
        assert_eq!(
            QR_SEND_LOGIN_ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,\
             image/avif,image/webp,image/apng,*/*;q=0.8"
        );
    }

    /// Lock that the QR Accept string is a strict superset of the TW
    /// Regular one — the difference is exactly the three image MIME
    /// types added in the middle. If a future WPF tweak narrows the
    /// QR Accept this assertion will fail loudly.
    #[test]
    fn qr_send_login_accept_extends_tw_regular_with_image_mime_types() {
        let tw_accept = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
        for token in tw_accept.split(',') {
            assert!(
                QR_SEND_LOGIN_ACCEPT.contains(token),
                "QR Accept missing TW Regular token `{token}`"
            );
        }
        for image_token in ["image/avif", "image/webp", "image/apng"] {
            assert!(
                QR_SEND_LOGIN_ACCEPT.contains(image_token),
                "QR Accept missing image token `{image_token}`"
            );
        }
    }
}
