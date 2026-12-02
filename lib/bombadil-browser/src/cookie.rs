use std::fmt::Display;

use anyhow::{Result, anyhow};
use cdp_protocol::cdp::browser_protocol::network;
use stdx::secret::Secret;
use url::Url;

/// With an empty or `=`-only value, the "name" is probably a value someone
/// passed without a name (like `--cookie dG9rZW4==`), so it's kept secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CookieName {
    Plain(String),
    Secret(Secret),
}

impl CookieName {
    pub fn expose(&self) -> &str {
        match self {
            CookieName::Plain(name) => name,
            CookieName::Secret(secret) => secret.expose(),
        }
    }
}

impl Display for CookieName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CookieName::Plain(name) => f.write_str(name),
            CookieName::Secret(secret) => Display::fmt(secret, f),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserCookie {
    pub name: CookieName,
    pub value: Secret,
    pub domain: Option<String>,
    pub path: Option<String>,
    pub secure: bool,
    pub http_only: bool,
}

impl BrowserCookie {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("cookie must not be empty".into());
        }

        let mut segments = raw.split(';').map(str::trim);
        let name_value = segments
            .next()
            .ok_or_else(|| "cookie must start with NAME=VALUE".to_string())?;
        let (name, value) = name_value
            .split_once('=')
            .ok_or_else(|| "cookie must start with NAME=VALUE".to_string())?;
        if name.is_empty() {
            return Err("cookie name must not be empty".into());
        }

        let value = unquote(value);
        let name = if value.bytes().all(|byte| byte == b'=') {
            CookieName::Secret(name.to_string().into())
        } else {
            CookieName::Plain(name.to_string())
        };
        let mut cookie = BrowserCookie {
            name,
            value: value.into(),
            domain: None,
            path: None,
            secure: false,
            http_only: false,
        };

        for segment in segments {
            if segment.is_empty() {
                continue;
            }
            if let Some((attribute, attribute_value)) = segment.split_once('=')
            {
                match attribute.trim().to_ascii_lowercase().as_str() {
                    "domain" => {
                        cookie.domain = Some(unquote(attribute_value.trim()));
                    }
                    "path" => {
                        cookie.path = Some(unquote(attribute_value.trim()));
                    }
                    other => return Err(unknown_attribute(other)),
                }
            } else {
                match segment.to_ascii_lowercase().as_str() {
                    "secure" => cookie.secure = true,
                    "httponly" => cookie.http_only = true,
                    other => return Err(unknown_attribute(other)),
                }
            }
        }

        Ok(cookie)
    }
}

impl Display for BrowserCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}={}", self.name, self.value)?;
        if let Some(domain) = &self.domain {
            write!(f, "; Domain={domain}")?;
        }
        if self.http_only {
            write!(f, "; HttpOnly")?;
        }
        if let Some(path) = &self.path {
            write!(f, "; Path={path}")?;
        }
        if self.secure {
            write!(f, "; Secure")?;
        }
        Ok(())
    }
}

/// Only echoes the attribute if it's a real Set-Cookie one. Anything else
/// could be the rest of a secret value containing a `;`.
fn unknown_attribute(attribute: &str) -> String {
    const SUPPORTED: &str = "supported are Domain, Path, Secure and HttpOnly";
    if matches!(
        attribute,
        "expires" | "max-age" | "samesite" | "partitioned" | "priority"
    ) {
        format!("unsupported cookie attribute {attribute:?}, {SUPPORTED}")
    } else {
        format!("unknown cookie attribute, {SUPPORTED}")
    }
}

pub fn build_cookie_param(
    cookie: &BrowserCookie,
    origin: &Url,
) -> Result<network::CookieParam> {
    let mut builder = network::CookieParam::builder()
        .name(cookie.name.expose())
        .value(cookie.value.expose());

    if cookie.domain.is_some() || cookie.path.is_some() {
        let domain = cookie
            .domain
            .as_deref()
            .or_else(|| origin.host_str())
            .ok_or_else(|| anyhow!("origin URL has no host"))?;
        builder = builder
            .domain(domain)
            .path(cookie.path.as_deref().unwrap_or("/"))
            .secure(cookie.secure || origin.scheme() == "https");
        if cookie.http_only {
            builder = builder.http_only(true);
        }
    } else {
        builder = builder.url(origin.as_str());
        if cookie.secure {
            builder = builder.secure(true);
        }
        if cookie.http_only {
            builder = builder.http_only(true);
        }
    }

    builder
        .build()
        .map_err(|s| anyhow!("build CookieParam failed: {s}"))
}

fn unquote(value: &str) -> String {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value[1..value.len() - 1].to_string()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::{
        Generator, TestCase,
        generators::{booleans, sampled_from, text, urls},
    };
    use stdx::secret::REDACTED;

    #[test]
    fn parse_name_value_only() {
        let cookie = BrowserCookie::parse("session=abc").unwrap();
        assert_eq!(cookie.name.expose(), "session");
        assert_eq!(cookie.value.expose(), "abc");
        assert_eq!(cookie.domain, None);
        assert_eq!(cookie.path, None);
        assert!(!cookie.secure);
        assert!(!cookie.http_only);
    }

    #[test]
    fn parse_value_with_equals_sign() {
        let cookie = BrowserCookie::parse("token=a=b=c").unwrap();
        assert_eq!(cookie.name.expose(), "token");
        assert_eq!(cookie.value.expose(), "a=b=c");
    }

    #[test]
    fn parse_set_cookie_attributes() {
        let cookie = BrowserCookie::parse(
            "session=abc; Domain=.example.com; Path=/app; Secure; HttpOnly",
        )
        .unwrap();
        assert_eq!(cookie.name.expose(), "session");
        assert_eq!(cookie.value.expose(), "abc");
        assert_eq!(cookie.domain.as_deref(), Some(".example.com"));
        assert_eq!(cookie.path.as_deref(), Some("/app"));
        assert!(cookie.secure);
        assert!(cookie.http_only);
    }

    #[test]
    fn parse_domain_is_case_insensitive() {
        let cookie =
            BrowserCookie::parse("session=abc; domain=localhost").unwrap();
        assert_eq!(cookie.domain.as_deref(), Some("localhost"));
    }

    #[test]
    fn rejects_unknown_attribute() {
        assert!(BrowserCookie::parse("session=abc; Expires=Wed").is_err());
    }

    /// See: https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Set-Cookie#cookie-namecookie-value
    pub fn cookie_name() -> impl Generator<String> {
        text()
            .min_size(1)
            .min_codepoint(0x21)
            .max_codepoint(0x7E)
            .exclude_characters("()<>@,;:\\\"/[]?={}")
    }

    /// See: https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Set-Cookie#cookie-namecookie-value
    pub fn cookie_value() -> impl Generator<String> {
        text()
            .min_codepoint(0x21)
            .max_codepoint(0x7E)
            .exclude_characters("\",;\\")
    }

    #[hegel::test]
    fn name_without_a_value_is_secret(tc: TestCase) {
        let name = tc.draw(cookie_name().print_as_debug());
        let value = tc.draw(sampled_from(vec!["", "=", "==", "\"\""]));
        let cookie = BrowserCookie::parse(&format!("{name}={value}")).unwrap();
        assert_eq!(cookie.to_string(), format!("{REDACTED}={REDACTED}"));
        assert_eq!(format!("{:?}", cookie.name), format!("Secret({REDACTED})"));

        let origin = Url::parse("https://example.com").unwrap();
        let param = build_cookie_param(&cookie, &origin).unwrap();
        assert_eq!(param.name, name);
        assert_eq!(param.value, value.trim_matches('"'));
    }

    /// Everything round-trips except the value, which is printed redacted.
    #[hegel::test]
    fn roundtrip_display_parse(tc: TestCase) {
        let name = tc.draw(cookie_name().print_as_debug());
        let value = tc.draw(cookie_value().print_as_debug());
        let url = Url::parse(&tc.draw(urls())).unwrap_or_else(|_| {
            tc.reject();
        });
        let domain = url.domain().map(Into::into);
        let http_only = tc.draw(booleans());
        let path = if url.path() == "/" {
            None
        } else {
            Some(url.path().to_string())
        };
        let secure = tc.draw(booleans());
        let cookie = BrowserCookie {
            name: CookieName::Plain(name),
            value: value.into(),
            domain,
            http_only,
            path,
            secure,
        };
        let formatted = format!("{cookie}");
        let parsed = BrowserCookie::parse(&formatted).unwrap();
        assert_eq!(
            parsed,
            BrowserCookie {
                value: REDACTED.to_string().into(),
                ..cookie
            }
        );
    }
}
