use std::sync::Mutex;
use tokio::process::{Child, Command};

static SPAWN_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn spawn_child_serialized(command: &mut Command) -> std::io::Result<Child> {
    let _guard = SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    command.env_remove("PASEO_PASSWORD").spawn()
}
