use std::sync::Mutex;
use tokio::process::{Child, Command};

static SPAWN_LOCK: Mutex<()> = Mutex::new(());

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(crate) fn configure_background_command(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

pub(crate) fn spawn_child_serialized(command: &mut Command) -> std::io::Result<Child> {
    let _guard = SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    configure_background_command(command)
        .env_remove("PASEO_PASSWORD")
        .spawn()
}
