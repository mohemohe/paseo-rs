//! Plugin host UI semantics and opaque view-tree bridging.
//!
//! This crate implements the plugin client compatibility surface: workspace
//! and agent panels, screens, sidebar and command-center items, composer pills,
//! attachment sources, React hooks and function components, React Native
//! primitives, host UI components, accessibility metadata, inline SVG
//! registration, React Query `useMutation`, `AbortController`, broad Zod
//! validation, event callback routing, subscriptions, and conversion into
//! UI-thread-safe owned descriptions. Raw Boa objects never cross this crate's
//! public API. Arbitrary npm packages, Node, and full React/React Native parity
//! remain out of scope.
#![forbid(unsafe_code)]

mod bundle;
mod client_paseo;
#[cfg(test)]
mod client_paseo_tests;
mod composer;
#[cfg(test)]
mod composer_item_tests;
#[cfg(test)]
mod composer_tests;
mod file_panel;
#[cfg(test)]
mod file_panel_tests;
mod host;
mod html_frame;
#[cfg(test)]
mod html_frame_tests;
#[cfg(test)]
mod intl_tests;
mod loader;
mod notification_open;
mod press;
#[cfg(test)]
mod press_tests;
mod render;
mod runtime;
mod schema;
mod shortcuts;
#[cfg(test)]
mod shortcuts_tests;
mod sidebar_view;
#[cfg(test)]
mod sidebar_view_tests;
#[cfg(test)]
mod tests;
mod themes;
mod timeline_transform;
mod timers;
mod translations;
mod types;

pub use bundle::ClientPluginBundle;
pub use notification_open::PluginNotificationOpened;
pub use runtime::{PluginUiRuntime, PluginUiShutdownReport};
pub use schema::PluginSchemaShape;
pub use sidebar_view::PluginSidebarView;
pub use themes::{PluginThemeAppearance, PluginThemeColors, PluginThemeContribution};
pub use timeline_transform::{
    TimelineTransformInput, TimelineTransformerContribution, TransformedTimelineItem,
};
pub use types::{
    ActionContribution, AttachmentSourceContribution, CommandCenterItemContribution, CommandTarget,
    ComposerPillBehavior, ComposerPillContribution, ComposerPillMenuEntry, ComposerSurface,
    ConsoleStream, FOCUSED_EVENT, FilePanelInput, HOVERED_EVENT, HostCallError, HostCompletion,
    HostComponentKind, HtmlFrameEvent, KeybindingContribution, NeutralNode, NeutralUiTree,
    PAN_GESTURE_EVENT, PRESSED_EVENT, PanelLayout, PanelRenderInput, PanelTheme, PluginClientHost,
    PluginComposerCommand, PluginComposerPillItem, PluginComposerRequest, PluginComposers,
    PluginContributions, PluginEntities, PluginFilePanel, PluginFileRequest, PluginFileTarget,
    PluginHostSummary, PluginIcon, PluginLegacySidebarItem, PluginPanelTab, PluginScreen,
    PluginSessionRequest, PluginSidebarFooterItem, PluginSidebarHeaderItem, PluginTabChange,
    PluginTextSelection, PluginToast, PluginUiDiagnostic, PluginUiDiagnosticKind, PluginUiEvent,
    PluginWorkspaceRowBadgeItem, RpcEventSink, RpcInvocation, RpcOutput, RpcSubscriptionEvent,
    SETTINGS_SECTION_TRAILING_KEY, SlashCommandContribution, SurfaceShortcuts, TimelineRenderInput,
    TimelineRendererRegistration, ToastVariant, WorkspacePanelContribution,
};

/// Apply the same SVG checks used for plugin contributions to a provider snapshot.
pub fn validate_icon_svg(svg: &str) -> bool {
    host::validate_inline_svg(svg).is_ok()
}

#[cfg(test)]
#[path = "../../../tests/support/paths.rs"]
mod test_paths;
