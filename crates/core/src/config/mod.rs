mod request_policy;
pub use request_policy::{RequestPolicy, RequestPolicyEnv};
mod listen;
mod model;
mod normalize;
mod object_shape;
mod path_edit;
mod store;
mod validate;

pub use listen::{DEFAULT_DAEMON_PORT, resolve_listen_address, resolve_managed_listen_address};
pub use model::*;

/// Validate persisted listen syntax independently of daemon bind support.
pub fn validate_listen_syntax(listen: &str) -> Result<(), String> {
    listen::validate_listen_syntax(listen)
}

pub use path_edit::{
    ConfigPathError, get_persisted_config_value, set_persisted_config_value,
    unset_persisted_config_value,
};
pub use store::{
    ConfigError, ParsedPersistedConfig, default_persisted_config, load_persisted_config,
    parse_persisted_config_str, parse_persisted_config_str_with_warnings, read_persisted_config,
    read_persisted_config_document, save_persisted_config,
};
