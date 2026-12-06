/// A supported Stripe API version, ordered oldest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ApiVersion {
    Acacia,
    Dahlia,
    Endive,
}

impl ApiVersion {
    pub const ALL: [ApiVersion; 3] = [ApiVersion::Acacia, ApiVersion::Dahlia, ApiVersion::Endive];

    /// The version string, as sent in the `Stripe-Version` header.
    pub fn as_str(self) -> &'static str {
        match self {
            ApiVersion::Acacia => "2025-02-24.acacia",
            ApiVersion::Dahlia => "2026-08-26.dahlia",
            ApiVersion::Endive => "2026-11-18.endive",
        }
    }

    pub fn parse(s: &str) -> Option<ApiVersion> {
        Self::ALL.into_iter().find(|v| v.as_str() == s)
    }

    /// The vendored OpenAPI spec for this version.
    pub fn spec_json(self) -> &'static str {
        match self {
            ApiVersion::Acacia => include_str!("../openapi/2025-02-24.acacia.json"),
            ApiVersion::Dahlia => include_str!("../openapi/2026-08-26.dahlia.json"),
            ApiVersion::Endive => include_str!("../openapi/2026-11-18.endive.json"),
        }
    }
}
