//! Plugin host UI semantics and opaque view-tree bridging.
//!
//! This crate implements the local fixture's required client compatibility
//! subset: workspace panels, command-center items, composer pills, attachment sources, fixture
//! hooks, host components, accessibility metadata, inline SVG registration,
//! event callback routing, subscriptions, and conversion into UI-thread-safe
//! owned descriptions. Raw Boa objects never cross this crate's public API.
//! General React, React Native, npm, Node, and community-plugin compatibility
//! remain explicitly out of scope.
#![forbid(unsafe_code)]

mod bundle;
mod host;
mod loader;
mod render;
mod runtime;
mod schema;
#[cfg(test)]
mod tests;
mod types;

pub use bundle::ClientPluginBundle;
pub use runtime::{PluginUiRuntime, PluginUiShutdownReport};
pub use schema::PluginSchemaShape;
pub use types::{
    AgentEventSink, AgentListInvocation, AttachmentSourceContribution,
    CommandCenterItemContribution, ComposerPillContribution, ConsoleStream, HostCallError,
    HostCompletion, HostComponentKind, NeutralNode, NeutralUiTree, PanelLayout, PanelRenderInput,
    PanelTheme, PluginAgent, PluginAgentSubscriptionEvent, PluginAgentUpdate, PluginClientHost,
    PluginContributions, PluginIcon, PluginScreen, PluginSidebarHeaderItem, PluginUiDiagnostic,
    PluginUiDiagnosticKind, PluginUiEvent, RpcEventSink, RpcInvocation, RpcOutput,
    RpcSubscriptionEvent, TimelineRenderInput, TimelineRendererRegistration,
    WorkspacePanelContribution,
};

/// Apply the same SVG checks used for plugin contributions to a provider snapshot.
pub fn validate_icon_svg(svg: &str) -> bool {
    host::validate_inline_svg(svg).is_ok()
}

#[cfg(test)]
#[path = "../../../tests/support/paths.rs"]
mod test_paths;
