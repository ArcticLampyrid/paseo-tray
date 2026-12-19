//! The `paseo` executable and the daemon home it acts on. The CLI is used only for what
//! paseo owns: lifecycle commands, pairing and config edits. Every invocation goes through
//! `argv`, so the program path and `--home` handling live in one place.

use crate::{config::Settings, home};
use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use std::{
    ffi::OsString,
    fmt,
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

    /// Runs to completion and returns stdout; a non-zero exit becomes an error carrying
    /// paseo's own message, a [`ReportedError`] when paseo reported it as JSON.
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
        let command = args.join(" ");
        let stderr = String::from_utf8_lossy(&out.stderr);
        if let Some(reported) = [&*stderr, &stdout]
            .into_iter()
            .find_map(|text| ReportedError::parse(&command, text))
        {
            return Err(reported.into());
        }
        let message = [stderr.trim(), stdout.trim()]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("no output");
        bail!("`paseo {command}` failed: {message}")
    }

    pub fn json<T: DeserializeOwned>(&self, args: &[&str]) -> Result<T> {
        let text = self.output(args)?;
        serde_json::from_str(&text)
            .with_context(|| format!("parsing `paseo {}` output", args.join(" ")))
    }
}

/// A failure paseo reported itself as JSON, in either of the forms v0.22.0 writes to
/// stderr with `--json`: the CLI's generic `{"error":{"code","message","details"?}}`
/// (pretty-printed by its `output` helpers), and the flat `{"code","message","action"?}`
/// of `daemon pair`, which may follow a diagnostic line. Older CLIs wrote the generic form
/// to stdout, so both streams are read. `details` is a stack trace, so only code and
/// message are kept. Callers branch on `code`, never on text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedError {
    pub command: String,
    pub code: String,
    pub message: String,
}

impl ReportedError {
    /// The report `text` ends with: a JSON object starting on some line and running to the
    /// end, after any diagnostic lines.
    fn parse(command: &str, text: &str) -> Option<ReportedError> {
        #[derive(serde::Deserialize)]
        struct Report {
            code: String,
            message: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Generic { error: Report },
            Flat(Report),
        }
        let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1));
        let report = starts
            .filter(|&start| text[start..].trim_start().starts_with('{'))
            .find_map(|start| serde_json::from_str::<Wire>(&text[start..]).ok())?;
        let (Wire::Generic { error: report } | Wire::Flat(report)) = report;
        Some(ReportedError {
            command: command.into(),
            code: report.code,
            message: report.message,
        })
    }
}

impl fmt::Display for ReportedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ReportedError {
            command,
            code,
            message,
        } = self;
        write!(f, "`paseo {command}` failed: {message} ({code})")
    }
}

impl std::error::Error for ReportedError {}

/// Stand-ins for `paseo` in tests.
#[cfg(test)]
pub mod fake {
    #[cfg(unix)]
    use super::*;

    /// What v0.22.0 writes to stderr for `daemon pair --json` with the relay off.
    pub const RELAY_OFF: &str = r#"{"code":"RELAY_DISABLED","message":"Relay pairing is disabled for this daemon.","action":"Run paseo daemon pair --relay --json to enable it explicitly."}"#;

    /// A `paseo` that exits with `status` after writing `stdout` and `stderr`.
    #[cfg(unix)]
    pub fn cli(dir: &Path, status: u8, stdout: &str, stderr: &str) -> Cli {
        use std::{fs, os::unix::fs::PermissionsExt};
        let script = dir.join("fake-paseo");
        fs::write(script.with_extension("out"), stdout).unwrap();
        fs::write(script.with_extension("err"), stderr).unwrap();
        fs::write(
            &script,
            format!("#!/bin/sh\ncat \"$0.out\"\ncat \"$0.err\" >&2\nexit {status}\n"),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        Cli::new(&Settings {
            cli_path: Some(script),
            home: Some(dir.join("home")),
            ..Settings::default()
        })
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fake::RELAY_OFF;

    #[test]
    fn json_failures_keep_message_and_code_but_not_the_stack() {
        let generic = r#"{
  "error": {
    "code": "CONFIG_SAVED_RELOAD_FAILED",
    "message": "Saved; reload failed: boom",
    "details": "Error: at x.js:1"
  }
}
"#;
        let reported = ReportedError::parse("daemon config set", generic).unwrap();
        assert_eq!(
            reported.to_string(),
            "`paseo daemon config set` failed: Saved; reload failed: boom \
             (CONFIG_SAVED_RELOAD_FAILED)"
        );
        let flat = format!("Offline pairing offer. Start with: paseo daemon start\n{RELAY_OFF}\n");
        let reported = ReportedError::parse("daemon pair --json", &flat).unwrap();
        assert_eq!(
            (reported.code.as_str(), reported.message.as_str()),
            (
                "RELAY_DISABLED",
                "Relay pairing is disabled for this daemon."
            )
        );
        for text in [
            "plain text",
            "RELAY_DISABLED",
            r#"{"action":"saved"}"#,
            r#"{"code":"X","message":"m"} trailing"#,
            "",
        ] {
            assert_eq!(ReportedError::parse("x", text), None, "{text:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn reported_failures_keep_their_code_through_anyhow() {
        let tmp = tempfile::tempdir().unwrap();
        let generic = r#"{"error":{"code":"CONFIG_INVALID","message":"bad"}}"#;
        for (stdout, stderr) in [("", generic), (generic, ""), ("", RELAY_OFF)] {
            let error = fake::cli(tmp.path(), 1, stdout, stderr)
                .output(&["daemon", "x", "--json"])
                .unwrap_err();
            let reported = error.downcast_ref::<ReportedError>().unwrap();
            assert_eq!(reported.command, "daemon x --json");
            assert_eq!(format!("{error:#}"), reported.to_string());
        }

        let error = fake::cli(tmp.path(), 1, "", "plain RELAY_DISABLED\n")
            .output(&["daemon", "pair"])
            .unwrap_err();
        assert!(error.downcast_ref::<ReportedError>().is_none());
        assert_eq!(
            format!("{error:#}"),
            "`paseo daemon pair` failed: plain RELAY_DISABLED"
        );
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
