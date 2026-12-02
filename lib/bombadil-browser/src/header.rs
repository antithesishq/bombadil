use std::fmt::{self, Display};

use stdx::secret::Secret;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeaderValue {
    Plain(String),
    Secret(Secret),
}

impl HeaderValue {
    pub fn new(name: &str, value: String) -> Self {
        if is_secret_name(name) {
            HeaderValue::Secret(value.into())
        } else {
            HeaderValue::Plain(value)
        }
    }

    pub fn is_secret(&self) -> bool {
        matches!(self, HeaderValue::Secret(_))
    }

    pub fn expose(&self) -> &str {
        match self {
            HeaderValue::Plain(value) => value,
            HeaderValue::Secret(secret) => secret.expose(),
        }
    }
}

impl Display for HeaderValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeaderValue::Plain(value) => f.write_str(value),
            HeaderValue::Secret(secret) => Display::fmt(secret, f),
        }
    }
}

const SECRET_NAME_PARTS: &[&str] = &[
    "auth",
    "bearer",
    "cookie",
    "credential",
    "csrf",
    "jwt",
    "key",
    "passwd",
    "password",
    "secret",
    "session",
    "signature",
    "token",
    "xsrf",
];

/// Deliberately broad: missing one leaks a credential, while a false hit
/// only means retyping a value when reproducing.
pub fn is_secret_name(name: &str) -> bool {
    let name = name.as_bytes();
    SECRET_NAME_PARTS.iter().any(|part| {
        name.windows(part.len())
            .any(|window| window.eq_ignore_ascii_case(part.as_bytes()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::{
        TestCase,
        generators::{booleans, sampled_from, text},
    };
    use stdx::secret::REDACTED;

    const TOKEN_CHARS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!#$%&'*+-.^_`|~";

    #[hegel::composite]
    fn secret_name(tc: &TestCase) -> String {
        let part = tc.draw(sampled_from(SECRET_NAME_PARTS.to_vec()));
        let part = if tc.draw(booleans()) {
            part.to_ascii_uppercase()
        } else {
            part.to_string()
        };
        let around = || text().alphabet(TOKEN_CHARS);
        format!("{}{part}{}", tc.draw(around()), tc.draw(around()))
    }

    /// Can't contain a secret keyword: the first letter of each is excluded.
    #[hegel::composite]
    fn plain_name(tc: &TestCase) -> String {
        let chars: String = TOKEN_CHARS
            .chars()
            .filter(|char| {
                !SECRET_NAME_PARTS
                    .iter()
                    .any(|part| part.starts_with(char.to_ascii_lowercase()))
            })
            .collect();
        tc.draw(text().alphabet(&chars))
    }

    #[hegel::test]
    fn value_of_secret_name_is_redacted(tc: TestCase) {
        let value = tc.draw(text());
        let header = HeaderValue::new(&tc.draw(secret_name()), value.clone());
        assert!(header.is_secret());
        assert_eq!(header.to_string(), REDACTED);
        assert_eq!(format!("{header:?}"), format!("Secret({REDACTED})"));
        assert_eq!(header.expose(), value);
    }

    #[hegel::test]
    fn value_of_plain_name_is_displayed(tc: TestCase) {
        let value = tc.draw(text());
        let header = HeaderValue::new(&tc.draw(plain_name()), value.clone());
        assert!(!header.is_secret());
        assert_eq!(header.to_string(), value);
        assert_eq!(header.expose(), value);
    }

    #[test]
    fn common_header_names() {
        for name in [
            "Authorization",
            "Proxy-Authorization",
            "Cookie",
            "Set-Cookie",
            "X-Api-Key",
            "X-CSRF",
            "X-Hub-Signature",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in ["Accept", "X-Flag", "User-Agent", "Keep-Alive", ""] {
            assert!(!is_secret_name(name), "{name}");
        }
    }
}
