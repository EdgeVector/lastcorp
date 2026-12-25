//! What an agent's shell may reach on this computer. The owner chooses it with
//! `lastcorp access`; every turn reads it again, so a change needs no restart.
use std::path::{Path, PathBuf};

/// The file in the app data folder that holds the choice.
const FILE: &str = "agent-access";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// The agent's desk and the developer tools of the system. The default.
    Desk,
    /// Everything the owner's own terminal reaches: files, sign-ins, local services.
    Full,
}

impl Access {
    pub fn name(self) -> &'static str {
        match self {
            Access::Desk => "desk",
            Access::Full => "full",
        }
    }
}

/// The owner's choice in this app data folder. Anything but `full` is the default.
pub fn read(data: &Path) -> Access {
    match std::fs::read_to_string(data.join(FILE)) {
        Ok(text) if text.trim() == Access::Full.name() => Access::Full,
        _ => Access::Desk,
    }
}

/// `lastcorp access [full|desk]`
pub fn command(data: &Path, args: &[String]) -> Result<String, String> {
    if std::env::var_os("LASTCORP_RUN_TOKEN").is_some() {
        return Err("The owner chooses what agents may reach".into());
    }
    let chosen = match args {
        [] => return Ok(read(data).name().into()),
        [one] if one == Access::Full.name() => Access::Full,
        [one] if one == Access::Desk.name() => Access::Desk,
        _ => return Err("usage: lastcorp access [full|desk]".into()),
    };
    let file: PathBuf = data.join(FILE);
    let fresh = data.join(format!("{FILE}.new"));
    std::fs::write(&fresh, format!("{}\n", chosen.name()))
        .and_then(|()| std::fs::rename(&fresh, &file))
        .map_err(|e| format!("cannot save {}: {e}", file.display()))?;
    Ok(chosen.name().into())
}
