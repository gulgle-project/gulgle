use axum::http::HeaderMap;
use axum::http::header::COOKIE;

use crate::refresh::REFRESH_TOKEN_TTL;

pub const REFRESH_COOKIE: &str = "gulgle-refresh";
pub const AUTH_CODE_COOKIE: &str = "sso-auth-code";

pub fn get_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            (key == name).then_some(value)
        })
}

/// Builds `Set-Cookie` values. `secure` decides the `Secure` attribute; see
/// [`secure_attribute`].
pub struct CookieJar {
    secure: bool,
}

impl CookieJar {
    pub fn new(dev_env: bool, headers: &HeaderMap) -> Self {
        Self {
            secure: !dev_env || is_secure_request(headers),
        }
    }

    // The refresh cookie is only ever presented by same-site fetches to
    // /api/auth, so Strict adds CSRF protection without breaking any flow.
    pub fn refresh(&self, token: &str) -> String {
        format!(
            "{REFRESH_COOKIE}={token}; HttpOnly; Path=/api/auth; Max-Age={}; SameSite=Strict{}",
            REFRESH_TOKEN_TTL.as_secs(),
            self.secure_attribute()
        )
    }

    pub fn clear_refresh(&self) -> String {
        format!(
            "{REFRESH_COOKIE}=; HttpOnly; Path=/api/auth; Max-Age=0; SameSite=Strict{}",
            self.secure_attribute()
        )
    }

    // Lax (not Strict) is required. Although we both set and read this cookie,
    // SameSite is evaluated against the site that *initiates* the request, not
    // the one that set the cookie: the /callback request is a top-level
    // redirect initiated by the OAuth provider (github.com), which browsers
    // treat as cross-site and therefore omit Strict cookies from, breaking
    // login. Lax cookies are still sent on top-level GET navigations.
    pub fn auth_code(&self, auth_code: &str) -> String {
        format!(
            "{AUTH_CODE_COOKIE}={auth_code}; HttpOnly; Path=/; SameSite=Lax{}",
            self.secure_attribute()
        )
    }

    pub fn clear_auth_code(&self) -> String {
        format!(
            "{AUTH_CODE_COOKIE}=; HttpOnly; Path=/; Max-Age=0; SameSite=Lax{}",
            self.secure_attribute()
        )
    }

    // Outside local development the Secure attribute is mandatory, regardless
    // of what protocol the (possibly misconfigured) proxy chain reports.
    // Only plain-http requests in a dev environment may omit it.
    fn secure_attribute(&self) -> &'static str {
        if self.secure { "; Secure" } else { "" }
    }
}

fn is_secure_request(headers: &HeaderMap) -> bool {
    // The server itself never terminates TLS, so only the proxy can tell.
    // Proxies may append their protocol to an existing forwarded chain.
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, value.parse().unwrap());
        }
        headers
    }

    #[test]
    fn reads_a_cookie_among_several() {
        let headers = headers(&[("cookie", "a=1; gulgle-refresh=x.y=; b=2")]);
        assert_eq!(get_cookie(&headers, REFRESH_COOKIE), Some("x.y="));
        assert_eq!(get_cookie(&headers, "missing"), None);
    }

    #[test]
    fn omits_secure_only_for_plain_http_in_development() {
        assert!(!CookieJar::new(true, &HeaderMap::new()).refresh("t").contains("Secure"));
        let forwarded = headers(&[("x-forwarded-proto", "HTTPS, http")]);
        assert!(CookieJar::new(true, &forwarded).refresh("t").ends_with("; Secure"));
        assert!(
            CookieJar::new(false, &HeaderMap::new())
                .refresh("t")
                .ends_with("; Secure")
        );
    }

    #[test]
    fn keeps_the_node_server_cookie_attributes() {
        let jar = CookieJar::new(false, &HeaderMap::new());
        assert_eq!(
            jar.refresh("t"),
            "gulgle-refresh=t; HttpOnly; Path=/api/auth; Max-Age=2592000; SameSite=Strict; Secure"
        );
        assert_eq!(
            jar.auth_code("c"),
            "sso-auth-code=c; HttpOnly; Path=/; SameSite=Lax; Secure"
        );
    }
}
