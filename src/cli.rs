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

#[derive(Debug, Clone, PartialEq, Eq)]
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
    pub fn argv(&self, args: &[&str]) -> Result<Vec<OsString>> {
        Ok(std::iter::once(self.program()?.into_os_string())
            .chain(args.iter().map(OsString::from))
            .chain(["--home".into(), self.home.clone().into_os_string()])
            .collect())
    }

    /// Fails as running it would: the program is an executable file, or one on `PATH`.
    pub fn ensure_installed(&self) -> Result<()> {
        self.program().map(drop)
    }

    /// The program, found as a shell would. That matters on Windows, where npm installs
    /// `paseo.cmd`, which `Command` finds only by its full name.
    fn program(&self) -> Result<PathBuf> {
        which::which(&self.program).map_err(|_| self.not_found())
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
        let argv = self.argv(args)?;
        let mut command = Command::new(&argv[0]);
        // The tray has no console, so Windows would open one for each console program.
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            windows::Win32::System::Threading::CREATE_NO_WINDOW.0,
        );
        let out = command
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
        let message = json_error(&stdout).unwrap_or_else(|| {
            [stderr.trim(), stdout.trim()]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or("no output")
                .into()
        });
        bail!("`paseo {}` failed: {message}", args.join(" "))
    }

    pub fn json<T: DeserializeOwned>(&self, args: &[&str]) -> Result<T> {
        let text = self.output(args)?;
        serde_json::from_str(&text)
            .with_context(|| format!("parsing `paseo {}` output", args.join(" ")))
    }
}

/// With `--json`, paseo reports a failure on stdout as `{"error":{"code","message","details"?}}`
/// (upstream CLI `output` helpers). `details` is a stack trace, so only code and message are kept.
fn json_error(stdout: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Failure {
        error: Reported,
    }
    #[derive(serde::Deserialize)]
    struct Reported {
        code: String,
        message: String,
    }
    let Failure { error } = serde_json::from_str(stdout).ok()?;
    Some(format!("{} ({})", error.message, error.code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_failures_keep_message_and_code_but_not_the_stack() {
        let stdout = r#"{"error":{"code":"CONFIG_SAVED_RELOAD_FAILED",
            "message":"Saved; reload failed: boom","details":"Error: at x.js:1"}}"#;
        assert_eq!(
            json_error(stdout).as_deref(),
            Some("Saved; reload failed: boom (CONFIG_SAVED_RELOAD_FAILED)")
        );
        assert_eq!(json_error("plain text"), None);
        assert_eq!(json_error(r#"{"action":"saved"}"#), None);
    }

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
        let home = std::path::absolute("/srv/paseo").unwrap();
        let exe = std::env::current_exe().unwrap();
        assert_eq!(
            cli(exe.to_str().unwrap())
                .argv(&["daemon", "start"])
                .unwrap(),
            [
                exe.into_os_string(),
                "daemon".into(),
                "start".into(),
                "--home".into(),
                home.into_os_string()
            ]
        );
        assert!(cli("no-such-paseo-binary").argv(&[]).is_err());
    }

    #[cfg(unix)]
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

    /// npm's shims are `paseo.cmd`: found without the extension and run by full name, with
    /// arguments reaching node intact through `cmd.exe` (JSON values, paths with spaces).
    /// Needs node, as a real shim does.
    #[cfg(windows)]
    #[test]
    fn batch_shims_are_found_and_run() {
        let Ok(node) = which::which("node") else {
            eprintln!("skipped: node is not on PATH");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("npm bin");
        let home = tmp.path().join("paseo home");
        std::fs::create_dir(&bin).unwrap();
        let shim = bin.join("fake-paseo.cmd");
        std::fs::write(
            &shim,
            format!(
                "@echo off
\"{}\" -e \"console.log(JSON.stringify(process.argv.slice(1)))\" %*
",
                node.display()
            ),
        )
        .unwrap();
        let fake = Cli::new(&Settings {
            cli_path: Some(bin.join("fake-paseo")),
            home: Some(home.clone()),
            ..Settings::default()
        })
        .unwrap();
        fake.ensure_installed().unwrap();
        assert_eq!(fake.argv(&[]).unwrap()[0], shim.into_os_string());
        let args = [
            "daemon",
            "config",
            "set",
            "daemon.hostnames",
            r#"["a","b c"]"#,
        ];
        let received: Vec<String> = fake.json(&args).unwrap();
        let home = home.to_str().unwrap();
        assert_eq!(received, [&args[..], &["--home", home]].concat());
    }
}
