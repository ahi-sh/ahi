//! Wire protocol re-export and provider catalog routing.

pub use ahi_agent::Protocol;

/// Where a provider's model catalog is fetched from on explicit refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogRoute {
    /// The gateway-specific `GET <origin>/agent/models.json` convention.
    GatewayConvention,
    /// The provider's own `GET <baseUrl>/models` list.
    StandardModels,
}

pub(crate) const fn catalog_route(protocol: Protocol) -> CatalogRoute {
    match protocol {
        Protocol::OpenAiCompletions => CatalogRoute::GatewayConvention,
        Protocol::OpenAiResponses | Protocol::AnthropicMessages => CatalogRoute::StandardModels,
    }
}
