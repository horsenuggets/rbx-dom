use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context};
use clap::Parser;
use roblox_install::RobloxStudio;
use tempfile::{Builder, NamedTempFile};

use crate::api_dump::Dump;

use super::{check_cancelled, studio_application_path, OwnedChild, CANCELLATION};

const DUMP_TIMEOUT: Duration = Duration::from_secs(60);

/// Generate an API dump from the system's Roblox Studio installation.
#[derive(Debug, Parser)]
pub struct DumpSubcommand {
    /// Where to output the API dump. The extension must be JSON (.json)
    pub output: PathBuf,
}

impl DumpSubcommand {
    pub fn run(&self) -> anyhow::Result<()> {
        check_cancelled()?;
        ensure_output_absent(&self.output)?;
        let studio_install =
            RobloxStudio::locate().context("Could not locate Roblox Studio install")?;
        self.run_with_studio(&studio_install)
    }

    pub(super) fn run_with_studio(&self, studio_install: &RobloxStudio) -> anyhow::Result<()> {
        if self.output.extension().unwrap_or_default() != "json" {
            bail!("The output path must have a .json extension")
        }

        check_cancelled()?;
        ensure_output_absent(&self.output)?;
        // Stage beside the output so cancellation or a failed dump cannot publish a partial
        // file, and the final persist stays on the same filesystem.
        let parent = self
            .output
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let dump = Builder::new()
            .prefix("rbx-dom-api-dump-")
            .suffix(".json")
            .tempfile_in(parent)?;
        check_cancelled()?;
        let deadline = Instant::now() + DUMP_TIMEOUT;
        let mut child = OwnedChild(
            Command::new(studio_application_path(studio_install)?)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .arg("-FullAPI")
                .arg(dump.path())
                .spawn()
                .context("Could not launch Roblox Studio -FullAPI")?,
        );
        child.wait_until(deadline, &CANCELLATION)?;
        publish_dump(dump, &self.output)
    }
}

pub(super) fn ensure_output_absent(output: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(output) {
        Ok(_) => bail!("Output path already exists. Refusing to replace it"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Could not inspect output path"),
    }
}

fn publish_dump(staged: NamedTempFile, output: &Path) -> anyhow::Result<()> {
    check_cancelled()?;
    let contents = fs::read(staged.path()).context("Could not read staged API dump")?;
    let dump: Dump = serde_json::from_slice(&contents).context("Invalid staged API dump")?;
    ensure!(
        !dump.classes.is_empty() && !dump.enums.is_empty(),
        "Staged API dump must contain classes and enums"
    );
    check_cancelled()?;
    staged
        .persist_noclobber(output)
        .context("Could not publish API dump")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_DUMP: &[u8] = br#"{
        "Classes": [{"Name": "Instance", "Superclass": "<<<ROOT>>>", "Members": []}],
        "Enums": [{"Name": "Axis", "Items": [{"Name": "X", "Value": 0}]}]
    }"#;

    #[test]
    fn invalid_dump_never_replaces_existing_output() {
        for contents in [
            b"".as_slice(),
            b"not JSON".as_slice(),
            b"{}".as_slice(),
            br#"{"Classes": [], "Enums": []}"#.as_slice(),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let output = directory.path().join("dump.json");
            fs::write(&output, VALID_DUMP).unwrap();
            let staged = NamedTempFile::new_in(directory.path()).unwrap();
            fs::write(staged.path(), contents).unwrap();
            let staged_path = staged.path().to_owned();
            assert!(publish_dump(staged, &output).is_err());
            assert_eq!(fs::read(&output).unwrap(), VALID_DUMP);
            assert!(!staged_path.exists());
        }
    }

    #[test]
    fn valid_dump_is_published_byte_exactly_to_new_output() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("dump.json");
        ensure_output_absent(&output).unwrap();
        let staged = NamedTempFile::new_in(directory.path()).unwrap();
        fs::write(staged.path(), VALID_DUMP).unwrap();
        publish_dump(staged, &output).unwrap();
        assert_eq!(fs::read(output).unwrap(), VALID_DUMP);
    }

    #[test]
    fn valid_dump_preserves_output_created_after_preflight() {
        for is_directory in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let output = directory.path().join("dump.json");
            ensure_output_absent(&output).unwrap();
            let staged = NamedTempFile::new_in(directory.path()).unwrap();
            fs::write(staged.path(), VALID_DUMP).unwrap();
            let staged_path = staged.path().to_owned();
            if is_directory {
                fs::create_dir(&output).unwrap();
            } else {
                fs::write(&output, b"previous dump").unwrap();
            }
            let error = DumpSubcommand {
                output: output.clone(),
            }
            .run()
            .unwrap_err();
            assert!(error.to_string().contains("already exists"));
            assert!(publish_dump(staged, &output).is_err());
            assert!(!staged_path.exists());
            if is_directory {
                assert!(output.is_dir());
            } else {
                assert_eq!(fs::read(&output).unwrap(), b"previous dump");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn dump_refuses_and_preserves_existing_or_racing_output_symlinks() {
        for dangling in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let output = directory.path().join("dump.json");
            let target = directory.path().join("target.json");
            if !dangling {
                fs::write(&target, b"unrelated target").unwrap();
            }
            ensure_output_absent(&output).unwrap();
            let staged = NamedTempFile::new_in(directory.path()).unwrap();
            fs::write(staged.path(), VALID_DUMP).unwrap();
            let staged_path = staged.path().to_owned();
            std::os::unix::fs::symlink(&target, &output).unwrap();
            let error = DumpSubcommand {
                output: output.clone(),
            }
            .run()
            .unwrap_err();
            assert!(error.to_string().contains("already exists"));
            assert!(publish_dump(staged, &output).is_err());
            assert!(!staged_path.exists());
            assert_eq!(fs::read_link(&output).unwrap(), target);
            if dangling {
                assert!(fs::symlink_metadata(&target).is_err());
            } else {
                assert_eq!(fs::read(&target).unwrap(), b"unrelated target");
            }
        }
    }
}
