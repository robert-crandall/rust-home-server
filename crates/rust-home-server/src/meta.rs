use std::borrow::Cow;

/// App-specific identity metadata supplied by a downstream application.
///
/// Replaces compile-time string replacement for runtime values owned by the
/// shared backend crate (session cookie name, OpenAPI document metadata,
/// local MCP client config slug, and test push titles).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppMeta {
    pub name: Cow<'static, str>,
    pub slug: Cow<'static, str>,
    pub session_cookie: Cow<'static, str>,
    pub version: Cow<'static, str>,
    pub description: Cow<'static, str>,
}

impl AppMeta {
    pub const DEFAULT: Self = Self::new(
        "Rust Home Server",
        "rust-home-server",
        "rust_home_server_session",
        env!("CARGO_PKG_VERSION"),
        "Self-hosted homelab web portal and MCP backend.",
    );

    pub const fn new(
        name: &'static str,
        slug: &'static str,
        session_cookie: &'static str,
        version: &'static str,
        description: &'static str,
    ) -> Self {
        Self {
            name: Cow::Borrowed(name),
            slug: Cow::Borrowed(slug),
            session_cookie: Cow::Borrowed(session_cookie),
            version: Cow::Borrowed(version),
            description: Cow::Borrowed(description),
        }
    }

    pub fn api_title(&self) -> String {
        format!("{} API", self.name)
    }

    pub fn validate(&self) -> Result<(), String> {
        let name = self.name.as_ref();
        if name.trim().is_empty() || name.chars().any(char::is_control) {
            return Err("AppMeta.name must be non-empty and contain no control characters".into());
        }

        validate_slug(self.slug.as_ref())?;
        validate_cookie_name(self.session_cookie.as_ref())?;

        let version = self.version.as_ref();
        if version.trim().is_empty() || version.chars().any(char::is_control) {
            return Err(
                "AppMeta.version must be non-empty and contain no control characters".into(),
            );
        }

        Ok(())
    }
}

impl Default for AppMeta {
    fn default() -> Self {
        Self::DEFAULT
    }
}

pub fn validate_slug(slug: &str) -> Result<(), String> {
    let mut chars = slug.chars();
    let Some(first) = chars.next() else {
        return Err("app slug must not be empty".into());
    };
    if !matches!(first, 'a'..='z' | '0'..='9')
        || !chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-' | '_'))
    {
        return Err(format!(
            "app slug '{slug}' must start with [a-z0-9] and contain only [a-z0-9_-]"
        ));
    }
    Ok(())
}

pub fn validate_cookie_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("session cookie name must not be empty".into());
    }
    // RFC 6265 cookie-name is an RFC 2616 token: visible ASCII excluding separators.
    let valid = name.bytes().all(|b| {
        (0x21..=0x7E).contains(&b)
            && !matches!(
                b,
                b'(' | b')'
                    | b'<'
                    | b'>'
                    | b'@'
                    | b','
                    | b';'
                    | b':'
                    | b'\\'
                    | b'"'
                    | b'/'
                    | b'['
                    | b']'
                    | b'?'
                    | b'='
                    | b'{'
                    | b'}'
            )
    });
    if !valid {
        return Err(format!(
            "session cookie name '{name}' must be a valid HTTP token"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_meta_is_valid() {
        AppMeta::DEFAULT.validate().expect("default meta valid");
        assert_eq!(AppMeta::DEFAULT.api_title(), "Rust Home Server API");
    }

    #[test]
    fn rejects_invalid_slug_and_cookie_name() {
        let mut bad_slug = AppMeta::DEFAULT;
        bad_slug.slug = Cow::Borrowed("Bad/Slug");
        assert!(bad_slug.validate().is_err());

        let mut bad_cookie = AppMeta::DEFAULT;
        bad_cookie.session_cookie = Cow::Borrowed("bad; Path=/");
        assert!(bad_cookie.validate().is_err());

        let mut empty_name = AppMeta::DEFAULT;
        empty_name.name = Cow::Borrowed("   ");
        assert!(empty_name.validate().is_err());
    }
}
