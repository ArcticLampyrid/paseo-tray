//! The `paseo` executable and the daemon home it acts on. The CLI is used only for what
//! paseo owns: lifecycle commands, pairing and config edits. Every invocation goes through
//! `argv`, so the program path and `--home` handling live in one place.

use crate::{config::Settings, home};
use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use std::{
    ffi::OsString,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Debug, Clone)]
pub struct Cli {
    program: OsString,
    home: PathBuf,
}

impl Cli {
    pub fn new(settings: &Settings) -> Result<Self> {
        Ok(Self {
            program: settings
                .cli_path
                .clone()
                .map_or_else(|| "paseo".into(), Into::into),
            home: home::resolve(settings.home.as_deref())?,
        })
    }

    /// The daemon home, resolved as paseo resolves it.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Full command line, program first. `--home` goes last because it is
    /// declared on each subcommand rather than reliably inherited.
    pub fn argv(&self, args: &[&str]) -> Vec<OsString> {
        std::iter::once(self.program.clone())
            .chain(args.iter().map(OsString::from))
            .chain(["--home".into(), self.home.clone().into_os_string()])
            .collect()
    }

    /// Fails as running it would: the program is an executable file, or one on `PATH`.
    pub fn ensure_installed(&self) -> Result<()> {
        which::which(&self.program)
            .map(|_| ())
            .map_err(|_| self.not_found())
    }

    fn not_found(&self) -> anyhow::Error {
        anyhow::anyhow!(
            "paseo CLI not found ({}); set `cli_path` in the tray config or add it to PATH",
            self.program.to_string_lossy()
        )
    }

    /// Runs to completion and returns stdout; a non-zero exit becomes an error
    /// carrying paseo's own message.
    pub fn output(&self, args: &[&str]) -> Result<String> {
        let argv = self.argv(args);
        let out = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| match e.kind() {
                ErrorKind::NotFound => self.not_found(),
                _ => anyhow::Error::from(e).context("running paseo"),
            })?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if out.status.success() {
            return Ok(stdout);
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let message = [stderr.trim(), stdout.trim()]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("no output");
        bail!("`paseo {}` failed: {message}", args.join(" "))
    }

    pub fn json<T: DeserializeOwned>(&self, args: &[&str]) -> Result<T> {
        let text = self.output(args)?;
        serde_json::from_str(&text)
            .with_context(|| format!("parsing `paseo {}` output", args.join(" ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(path: &str) -> Cli {
        Cli::new(&Settings {
            cli_path: Some(path.into()),
            home: Some("/srv/paseo".into()),
            ..Settings::default()
        })
        .unwrap()
    }

    #[test]
    fn every_command_names_the_resolved_home() {
        assert_eq!(
            cli("paseo").argv(&["daemon", "start"]),
            ["paseo", "daemon", "start", "--home", "/srv/paseo"].map(OsString::from)
        );
    }

    #[test]
    fn installation_is_checked_like_exec_would() {
        assert!(cli("/bin/sh").ensure_installed().is_ok());
        assert!(cli("sh").ensure_installed().is_ok(), "found on PATH");
        assert!(
            cli("/etc/hostname").ensure_installed().is_err(),
            "not executable"
        );
        assert!(cli("no-such-paseo-binary").ensure_installed().is_err());
    }
}
