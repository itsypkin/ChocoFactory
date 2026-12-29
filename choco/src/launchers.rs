//! `choco plan launchers get|set` (#452). `choco` reads and writes the file in
//! this user's config folder itself; the daemon has no route that writes it.
//! Both commands first ask the daemon which folder it reads, and touch no file
//! unless it is this one.

use std::path::PathBuf;
use std::time::Duration;

use chocofactory_core::plan_launchers::{EffectiveCommands, Harness, StartCommand, StartCommands};

use crate::cli::LaunchersCmd;
use crate::client::{Client, ClientError};

/// The wait for the daemon's status, as `server status` waits.
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn run(client: &Client, command: LaunchersCmd) -> Result<EffectiveCommands, ClientError> {
    let status = client.server_status(STATUS_TIMEOUT).await?;
    let local = chocofactory_core::paths::config_root();
    let root = matching_root(local, &status.config_root)?;
    let refused = |err: chocofactory_core::plan_launchers::LaunchersError| {
        ClientError::Launchers(err.to_string())
    };
    let commands = match command {
        LaunchersCmd::Get => StartCommands::load(&root).map_err(refused)?,
        LaunchersCmd::Set { claude, omp } => {
            // Every given value is checked before anything is read or written.
            let given = |harness, typed: Option<String>| {
                typed
                    .map(|typed| StartCommand::from_flag(harness, typed))
                    .transpose()
                    .map_err(refused)
            };
            let claude = given(Harness::Claude, claude)?;
            let omp = given(Harness::Omp, omp)?;
            let commands = match (claude, omp) {
                // The old file is not read, so this also repairs a bad one.
                (Some(claude), Some(omp)) => StartCommands { claude, omp },
                (claude, omp) => {
                    let mut commands = StartCommands::load(&root).map_err(refused)?;
                    if let Some(claude) = claude {
                        commands.claude = claude;
                    }
                    if let Some(omp) = omp {
                        commands.omp = omp;
                    }
                    commands
                }
            };
            commands.save(&root).map_err(refused)?;
            commands
        }
    };
    Ok(commands.effective())
}

/// This user's config folder `local`, refused unless the daemon reports the
/// same spelling of it. It guards against editing a file the local daemon does
/// not read; it does not tell which computer the daemon runs on.
fn matching_root(local: Option<PathBuf>, daemon: &str) -> Result<PathBuf, ClientError> {
    let unknown = |why: String| {
        ClientError::Launchers(format!(
            "cannot determine this user's config folder: {why}; nothing was read or written"
        ))
    };
    let Some(local) = local else {
        return Err(unknown("HOME is not set".to_string()));
    };
    let Some(spelled) = local.to_str() else {
        return Err(unknown(format!("{local:?} is not valid UTF-8")));
    };
    if !local.is_absolute() {
        return Err(unknown(format!(
            "{spelled:?} is not an absolute path (check HOME)"
        )));
    }
    // The daemon's report is lossy for a folder that is not valid UTF-8, and
    // what is left can be the spelling of another folder.
    if daemon.contains(char::REPLACEMENT_CHARACTER) {
        return Err(ClientError::Launchers(format!(
            "the daemon reports its config folder as {daemon}, which may not be its real \
             spelling (U+FFFD stands for bytes that are not valid UTF-8); nothing was read or \
             written"
        )));
    }
    if spelled != daemon {
        return Err(ClientError::Launchers(format!(
            "the daemon's config folder is {daemon}, but this user's is {spelled}; nothing was \
             read or written"
        )));
    }
    Ok(local)
}
