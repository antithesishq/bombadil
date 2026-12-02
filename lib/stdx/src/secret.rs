use std::fmt::{self, Debug, Display};

pub const REDACTED: &str = "<redacted>";

/// Prints as [`REDACTED`] in `Debug` and `Display`. Use [`Secret::expose`]
/// to get the real value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Secret(value)
    }
}

impl Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::{TestCase, generators::text};

    #[hegel::test]
    fn only_expose_gives_the_value(tc: TestCase) {
        let value = tc.draw(text());
        let secret = Secret::from(value.clone());
        assert_eq!(secret.expose(), value);
        assert_eq!(format!("{secret}"), REDACTED);
        assert_eq!(format!("{secret:?}"), REDACTED);
        assert_eq!(format!("{secret:#?}"), REDACTED);
    }
}
