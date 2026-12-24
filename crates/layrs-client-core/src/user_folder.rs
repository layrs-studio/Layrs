//! Layrs' folder in the configuration of this computer's user.
use std::path::PathBuf;

pub(crate) fn user_configuration_folder() -> Option<PathBuf> {
    // A relative value would put the user's settings in the current project.
    let folder = |variable| {
        std::env::var_os(variable)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    if cfg!(windows) {
        folder("APPDATA").map(|base| base.join("Layrs"))
    } else if cfg!(target_os = "macos") {
        folder("HOME").map(|home| home.join("Library/Application Support/Layrs"))
    } else {
        folder("XDG_CONFIG_HOME")
            .or_else(|| folder("HOME").map(|home| home.join(".config")))
            .map(|base| base.join("layrs"))
    }
}
