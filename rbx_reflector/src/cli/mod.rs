mod defaults_place;
mod dump;
mod generate;
mod values;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, ExitStatus},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context};
use clap::Parser;

const POLL_INTERVAL: Duration = Duration::from_millis(100);
static CANCELLATION: Cancellation = Cancellation(AtomicBool::new(false));

struct Cancellation(AtomicBool);

impl Cancellation {
    fn check(&self) -> anyhow::Result<()> {
        ensure!(
            !self.0.load(Ordering::Relaxed),
            "Operation cancelled by a termination signal"
        );
        Ok(())
    }

    fn check_before(&self, deadline: Instant, timeout_message: &str) -> anyhow::Result<()> {
        self.check()?;
        ensure!(Instant::now() < deadline, "{timeout_message}");
        Ok(())
    }
}

pub fn install_cancellation_handler() -> anyhow::Result<()> {
    // Only record cancellation here. Resource owners clean up through normal error returns.
    // SIGKILL, process crashes, and forced OS termination cannot run these destructors.
    ctrlc::set_handler(|| CANCELLATION.0.store(true, Ordering::Relaxed))
        .context("Could not install the termination signal handler")
}

fn check_cancelled() -> anyhow::Result<()> {
    CANCELLATION.check()
}

fn studio_application_path(
    studio_install: &roblox_install::RobloxStudio,
) -> anyhow::Result<PathBuf> {
    let configured = std::env::var_os("ROBLOX_STUDIO_PATH");
    resolve_studio_application_path(
        studio_install.application_path(),
        configured.as_deref().map(Path::new),
    )
}

fn resolve_studio_application_path(
    discovered: &Path,
    configured: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let mut application = discovered;
    if let Some(configured) = configured {
        let metadata = fs::metadata(configured).with_context(|| {
            format!(
                "Could not inspect ROBLOX_STUDIO_PATH \"{}\"",
                configured.display()
            )
        })?;
        if metadata.is_file() {
            ensure!(
                configured.file_name() == discovered.file_name(),
                "ROBLOX_STUDIO_PATH file \"{}\" must match the discovered executable name \"{}\"",
                configured.display(),
                discovered.file_name().unwrap_or_default().to_string_lossy(),
            );
            // Some locators append bundle components even when given the executable itself.
            // Keep the installation's other paths and use only the exact declared file here.
            application = configured;
        } else {
            ensure!(
                metadata.is_dir(),
                "ROBLOX_STUDIO_PATH \"{}\" must be a directory or executable file",
                configured.display(),
            );
        }
    }

    let metadata = fs::metadata(application).with_context(|| {
        format!(
            "Could not inspect Roblox Studio executable \"{}\"",
            application.display()
        )
    })?;
    ensure!(
        metadata.is_file(),
        "Roblox Studio executable \"{}\" must be a file",
        application.display(),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o111 != 0,
            "Roblox Studio file \"{}\" is not executable",
            application.display(),
        );
    }
    Ok(application.to_owned())
}

#[cfg(target_os = "macos")]
fn studio_settings_root() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join("Library/Roblox"))
}

#[cfg(windows)]
fn studio_settings_root() -> Option<PathBuf> {
    dirs::data_local_dir().map(|local| local.join("Roblox"))
}

#[cfg(not(any(target_os = "macos", windows)))]
fn studio_settings_root() -> Option<PathBuf> {
    None
}

struct StudioPluginsDirectory {
    path: PathBuf,
    source: &'static str,
}

fn studio_plugins_directory(
    studio_install: &roblox_install::RobloxStudio,
    explicit: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let resolved = resolve_studio_plugins_directory(
        explicit,
        studio_settings_root().as_deref(),
        studio_install.plugins_path(),
    )?;
    println!(
        "Using Studio plugins directory \"{}\" from {}.",
        resolved.path.display(),
        resolved.source,
    );
    Ok(resolved.path)
}

fn validate_plugins_directory(path: &Path, source: &str) -> anyhow::Result<PathBuf> {
    ensure!(
        path.is_absolute(),
        "Studio plugins directory from {source} must be nonempty and absolute. \
         Set --studio-plugins-dir to an existing absolute directory",
    );
    let canonical = fs::canonicalize(path).with_context(|| {
        format!(
            "Could not resolve Studio plugins directory from {source}. \
             Check its existence and permissions or set --studio-plugins-dir"
        )
    })?;
    ensure!(
        canonical.is_dir(),
        "Studio plugins directory from {source} is not a directory. \
         Set --studio-plugins-dir to an existing absolute directory",
    );
    Ok(canonical)
}

fn is_global_settings_file(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix("GlobalSettings_"))
        .and_then(|name| name.strip_suffix(".xml"))
        .is_some_and(|schema| {
            !schema.is_empty() && schema.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn read_plugins_directory(reader: impl std::io::Read) -> anyhow::Result<Option<PathBuf>> {
    use xml::reader::{EventReader, XmlEvent};

    let mut items = Vec::new();
    let mut directory = None;
    let mut capture = None;
    for event in EventReader::new(reader) {
        // Parser diagnostics can contain unrelated setting values. Never expose them.
        match event.map_err(|_| anyhow::anyhow!("Could not read or parse settings XML"))? {
            XmlEvent::StartElement {
                name, attributes, ..
            } => {
                ensure!(
                    capture.is_none(),
                    "PluginsDir must contain only directory text"
                );
                if name.local_name == "Item" {
                    items.push(attributes.iter().any(|attribute| {
                        attribute.name.local_name == "class" && attribute.value == "Studio"
                    }));
                } else if name.local_name == "QDir"
                    && items.last() == Some(&true)
                    && attributes.iter().any(|attribute| {
                        attribute.name.local_name == "name" && attribute.value == "PluginsDir"
                    })
                {
                    ensure!(
                        directory.is_none(),
                        "Duplicate Studio PluginsDir properties"
                    );
                    capture = Some(String::new());
                }
            }
            XmlEvent::Characters(text) | XmlEvent::CData(text) | XmlEvent::Whitespace(text) => {
                if let Some(value) = &mut capture {
                    value.push_str(&text);
                }
            }
            XmlEvent::EndElement { name } => {
                if name.local_name == "QDir" {
                    if let Some(value) = capture.take() {
                        directory = Some(PathBuf::from(value));
                    }
                } else if name.local_name == "Item" {
                    items.pop();
                }
            }
            _ => {}
        }
    }
    Ok(directory)
}

fn resolve_studio_plugins_directory(
    explicit: Option<&Path>,
    settings_root: Option<&Path>,
    platform_default: &Path,
) -> anyhow::Result<StudioPluginsDirectory> {
    if let Some(path) = explicit {
        return Ok(StudioPluginsDirectory {
            path: validate_plugins_directory(path, "--studio-plugins-dir")?,
            source: "--studio-plugins-dir",
        });
    }

    let mut settings = Vec::new();
    if let Some(root) = settings_root {
        match fs::read_dir(root) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.context(
                        "Could not enumerate Studio settings. Check permissions or set --studio-plugins-dir",
                    )?;
                    if is_global_settings_file(&entry.file_name()) {
                        settings.push(entry.path());
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => bail!(
                "Could not enumerate Studio settings. Check permissions or set --studio-plugins-dir"
            ),
        }
    }
    settings.sort();

    let mut configured = None;
    for file in settings {
        let directory = (|| -> anyhow::Result<_> {
            let reader = fs::File::open(&file)
                .map_err(|_| anyhow::anyhow!("Could not open settings XML"))?;
            read_plugins_directory(std::io::BufReader::new(reader))
        })()
        .with_context(|| {
            format!(
                "Could not read Studio PluginsDir from \"{}\". \
                 Check the settings file and permissions or set --studio-plugins-dir",
                file.display(),
            )
        })?;
        if let Some(directory) = directory {
            let canonical = validate_plugins_directory(&directory, "persisted Studio PluginsDir")?;
            if let Some(previous) = &configured {
                ensure!(
                    previous == &canonical,
                    "Studio settings files disagree on PluginsDir. \
                     Select the intended directory with --studio-plugins-dir",
                );
            }
            configured = Some(canonical);
        }
    }

    if let Some(path) = configured {
        Ok(StudioPluginsDirectory {
            path,
            source: "persisted Studio PluginsDir",
        })
    } else {
        Ok(StudioPluginsDirectory {
            path: validate_plugins_directory(platform_default, "the platform locator")?,
            source: "the platform locator",
        })
    }
}

// Own only the child we spawned, never another Studio session or a process group.
struct OwnedChild(Child);

impl OwnedChild {
    fn ensure_running(&mut self) -> anyhow::Result<()> {
        check_cancelled()?;
        if let Some(status) = self.0.try_wait()? {
            bail!("Owned Studio exited before the native save completed ({status})");
        }
        Ok(())
    }

    fn wait_until(
        &mut self,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> anyhow::Result<ExitStatus> {
        loop {
            cancellation.check_before(deadline, "Timed out waiting for Roblox Studio -FullAPI")?;
            if let Some(status) = self.0.try_wait()? {
                cancellation.check()?;
                ensure!(status.success(), "Roblox Studio -FullAPI failed ({status})");
                return Ok(status);
            }
            thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
        }
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

use self::{
    defaults_place::DefaultsPlaceSubcommand, dump::DumpSubcommand, generate::GenerateSubcommand,
    values::ValuesSubcommand,
};

#[derive(Debug, Parser)]
#[clap(author, version, about)]
pub struct Args {
    #[clap(subcommand)]
    pub subcommand: Subcommand,
}

#[derive(Debug, Parser)]
pub enum Subcommand {
    Dump(DumpSubcommand),
    DefaultsPlace(DefaultsPlaceSubcommand),
    Generate(GenerateSubcommand),
    Values(ValuesSubcommand),
}

impl Args {
    pub fn run(&self) -> anyhow::Result<()> {
        check_cancelled()?;
        match &self.subcommand {
            Subcommand::Dump(sub) => sub.run(),
            Subcommand::DefaultsPlace(sub) => sub.run().map(|_| ()),
            Subcommand::Generate(sub) => sub.run(),
            Subcommand::Values(sub) => sub.run(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Read,
        process::{Command, Stdio},
        sync::mpsc,
    };

    use super::*;

    fn plugins_setting(path: &Path) -> String {
        let escaped = path
            .to_str()
            .unwrap()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!("<QDir name=\"PluginsDir\">{escaped}</QDir>")
    }

    fn settings_fixture(root: &Path, schema: u32, properties: &str) {
        fs::create_dir_all(root).unwrap();
        fs::write(
            root.join(format!("GlobalSettings_{schema}.xml")),
            format!("<roblox><Item class=\"Studio\"><Properties>{properties}</Properties></Item></roblox>"),
        )
        .unwrap();
    }

    #[test]
    fn plugins_resolver_explicit_option_bypasses_malformed_and_conflicting_settings() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("settings");
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        settings_fixture(&root, 12, &plugins_setting(&first));
        settings_fixture(&root, 13, &plugins_setting(&second));
        for malformed in [false, true] {
            if malformed {
                fs::write(root.join("GlobalSettings_14.xml"), "<invalid").unwrap();
            }
            let resolved = resolve_studio_plugins_directory(
                Some(&first),
                Some(&root),
                &directory.path().join("missing-default"),
            )
            .unwrap();
            assert_eq!(resolved.path, first.canonicalize().unwrap());
            assert_eq!(resolved.source, "--studio-plugins-dir");
        }
        let error = resolve_studio_plugins_directory(
            Some(&directory.path().join("missing")),
            Some(&root),
            &first,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("--studio-plugins-dir"));
    }

    #[test]
    fn plugins_resolver_prefers_configured_directory_and_agreeing_files() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("settings");
        let configured = directory.path().join("configured & plugins");
        let default = directory.path().join("default");
        fs::create_dir(&configured).unwrap();
        fs::create_dir(&default).unwrap();
        let setting = plugins_setting(&configured);
        settings_fixture(&root, 12, &setting);
        settings_fixture(&root, 13, &plugins_setting(&configured.join(".")));
        let resolved = resolve_studio_plugins_directory(None, Some(&root), &default).unwrap();
        assert_eq!(resolved.path, configured.canonicalize().unwrap());
        assert_eq!(resolved.source, "persisted Studio PluginsDir");
        fs::remove_dir(&default).unwrap();
        assert_eq!(
            resolve_studio_plugins_directory(None, Some(&root), &default)
                .unwrap()
                .path,
            resolved.path,
        );
    }

    #[test]
    fn plugins_resolver_uses_locator_only_when_settings_or_property_are_absent() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("settings");
        let default = directory.path().join("default");
        fs::create_dir(&default).unwrap();
        for settings_root in [None, Some(root.as_path())] {
            let resolved = resolve_studio_plugins_directory(None, settings_root, &default).unwrap();
            assert_eq!(resolved.path, default.canonicalize().unwrap());
            assert_eq!(resolved.source, "the platform locator");
        }
        fs::create_dir(&root).unwrap();
        for name in [
            "GlobalSettings_.xml",
            "GlobalSettings_latest.xml",
            "GlobalSettings_13.xml.bak",
            "Other_13.xml",
        ] {
            fs::write(root.join(name), "<malformed").unwrap();
        }
        for properties in ["", "<string name=\"Unrelated\">ignored</string>"] {
            settings_fixture(&root, 13, properties);
            let resolved = resolve_studio_plugins_directory(None, Some(&root), &default).unwrap();
            assert_eq!(resolved.source, "the platform locator");
        }
        for default in [
            directory.path().join("missing"),
            root.join("Other_13.xml"),
            PathBuf::from("relative"),
        ] {
            assert!(resolve_studio_plugins_directory(None, None, &default).is_err());
        }
    }

    #[test]
    fn plugins_parser_captures_only_studio_qdir_and_decodes_text() {
        let xml = r#"<roblox>
            <Item class="Other"><QDir name="PluginsDir">ignored</QDir></Item>
            <Item class="Studio"><Properties>
                <string name="PluginsDir">ignored</string>
                <QDir name="Other">ignored</QDir>
                <Item class="Other"><QDir name="PluginsDir">ignored</QDir></Item>
                <QDir name="PluginsDir"><![CDATA[plugins]]>&amp;more</QDir>
            </Properties></Item>
            <QDir name="PluginsDir">ignored</QDir>
        </roblox>"#;
        assert_eq!(
            read_plugins_directory(xml.as_bytes()).unwrap(),
            Some(PathBuf::from("plugins&more"))
        );
    }

    #[test]
    fn plugins_resolver_rejects_malformed_duplicate_and_conflicting_settings() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("settings");
        let default = directory.path().join("default");
        fs::create_dir(&default).unwrap();
        let setting = plugins_setting(&default);
        for properties in [
            "<string name=\"Unrelated\">unrelated-private-value</wrong>".to_owned(),
            format!("{setting}{setting}"),
            "<QDir name=\"PluginsDir\"><string>nested-private-value</string></QDir>".to_owned(),
        ] {
            settings_fixture(&root, 13, &properties);
            let error = format!(
                "{:#}",
                resolve_studio_plugins_directory(None, Some(&root), &default)
                    .err()
                    .unwrap()
            );
            assert!(error.contains("--studio-plugins-dir"));
            assert!(!error.contains("private-value"));
        }
        let other = directory.path().join("other");
        fs::create_dir(&other).unwrap();
        settings_fixture(&root, 13, &setting);
        settings_fixture(&root, 14, &plugins_setting(&other));
        let error = resolve_studio_plugins_directory(None, Some(&root), &default)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("disagree"));
        assert!(error.contains("--studio-plugins-dir"));
    }

    #[test]
    fn plugins_resolver_rejects_unusable_configured_directories_without_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("settings");
        let file = directory.path().join("file");
        fs::write(&file, "not a directory").unwrap();
        for path in [
            PathBuf::new(),
            PathBuf::from("relative"),
            directory.path().join("missing"),
            file,
        ] {
            settings_fixture(&root, 13, &plugins_setting(&path));
            let error = resolve_studio_plugins_directory(None, Some(&root), directory.path())
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("--studio-plugins-dir"));
            assert!(error.contains("persisted Studio PluginsDir"));
        }
    }

    #[test]
    fn plugins_resolver_rejects_unreadable_settings_and_enumeration_failures() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("settings");
        fs::create_dir(&root).unwrap();
        // A matching directory cannot be read as a settings XML file on any platform.
        fs::create_dir(root.join("GlobalSettings_13.xml")).unwrap();
        assert!(resolve_studio_plugins_directory(None, Some(&root), directory.path()).is_err());
        let not_directory = directory.path().join("not-directory");
        fs::write(&not_directory, "fixture").unwrap();
        let error = resolve_studio_plugins_directory(None, Some(&not_directory), directory.path())
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("enumerate"));
        assert!(error.contains("--studio-plugins-dir"));
    }

    #[test]
    fn plugins_resolution_never_changes_existing_plugins_or_settings() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("settings");
        let plugins = directory.path().join("plugins");
        fs::create_dir(&plugins).unwrap();
        let plugin = plugins.join("ExistingPlugin.rbxm");
        fs::write(&plugin, b"existing plugin bytes").unwrap();
        settings_fixture(&root, 13, &plugins_setting(&plugins));
        let settings = root.join("GlobalSettings_13.xml");
        let original = fs::read(&settings).unwrap();
        for explicit in [None, Some(plugins.as_path())] {
            resolve_studio_plugins_directory(explicit, Some(&root), &plugins).unwrap();
        }
        settings_fixture(&root, 14, "<malformed");
        assert!(resolve_studio_plugins_directory(None, Some(&root), &plugins).is_err());
        assert_eq!(fs::read(&settings).unwrap(), original);
        assert_eq!(fs::read(&plugin).unwrap(), b"existing plugin bytes");
        assert_eq!(fs::read_dir(&plugins).unwrap().count(), 1);
    }

    #[test]
    fn both_capture_commands_accept_plugins_directory_option() {
        for arguments in [
            vec![
                "rbx_reflector",
                "generate",
                "--studio-plugins-dir",
                "plugins",
                "output.msgpack",
            ],
            vec![
                "rbx_reflector",
                "defaults-place",
                "--studio-plugins-dir",
                "plugins",
                "--api-dump",
                "dump.json",
                "output.rbxlx",
            ],
        ] {
            let args = Args::try_parse_from(arguments).unwrap();
            let configured = match args.subcommand {
                Subcommand::Generate(command) => command.studio_plugins_dir,
                Subcommand::DefaultsPlace(command) => command.studio_plugins_dir,
                _ => unreachable!(),
            };
            assert_eq!(configured, Some(PathBuf::from("plugins")));
        }
    }

    fn executable_fixture(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture only, never launched").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn studio_resolver_preserves_discovered_executable_and_directory_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let discovered = directory.path().join("Contents/MacOS/RobloxStudio");
        executable_fixture(&discovered);
        for configured in [None, Some(directory.path())] {
            assert_eq!(
                resolve_studio_application_path(&discovered, configured).unwrap(),
                discovered,
            );
        }
    }

    #[test]
    fn studio_resolver_uses_exact_configured_executable_without_bundle_suffix() {
        let directory = tempfile::tempdir().unwrap();
        let configured = directory.path().join("RobloxStudio");
        executable_fixture(&configured);
        let discovered = configured.join("Contents/MacOS/RobloxStudio");
        assert_eq!(
            resolve_studio_application_path(&discovered, Some(&configured)).unwrap(),
            configured,
        );
    }

    #[test]
    fn studio_resolver_rejects_invalid_configuration_without_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let discovered = directory.path().join("installed/RobloxStudio");
        executable_fixture(&discovered);
        let mismatched = directory.path().join("OtherApplication");
        executable_fixture(&mismatched);
        let error = resolve_studio_application_path(&discovered, Some(&mismatched))
            .unwrap_err()
            .to_string();
        assert!(error.contains("ROBLOX_STUDIO_PATH"));
        assert!(error.contains("must match the discovered executable name"));
        let missing = directory.path().join("missing/RobloxStudio");
        let error = resolve_studio_application_path(&discovered, Some(&missing))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Could not inspect ROBLOX_STUDIO_PATH"));
        assert!(error.contains(&missing.display().to_string()));
    }

    #[test]
    fn studio_resolver_rejects_invalid_discovered_executable() {
        let directory = tempfile::tempdir().unwrap();
        for discovered in [
            directory.path().join("missing"),
            directory.path().to_owned(),
        ] {
            for configured in [None, Some(directory.path())] {
                let error = resolve_studio_application_path(&discovered, configured)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("Roblox Studio executable"));
                assert!(error.contains(&discovered.display().to_string()));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn studio_resolver_rejects_nonexecutable_files() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let configured = directory.path().join("RobloxStudio");
        executable_fixture(&configured);
        fs::set_permissions(&configured, fs::Permissions::from_mode(0o600)).unwrap();
        let discovered = configured.join("Contents/MacOS/RobloxStudio");
        for (discovered, configured) in [
            (discovered.as_path(), Some(configured.as_path())),
            (configured.as_path(), None),
        ] {
            let error = resolve_studio_application_path(discovered, configured)
                .unwrap_err()
                .to_string();
            assert!(error.contains("is not executable"));
        }
    }

    fn test_child(mode: &str) -> OwnedChild {
        OwnedChild(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cli::tests::owned_process_fixture",
                    "--nocapture",
                ])
                .env("RBX_REFLECTOR_CHILD_TEST", mode)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    // Spawn only this test executable, never Studio, a shell, or unrelated processes.
    #[test]
    fn owned_process_fixture() {
        match std::env::var("RBX_REFLECTOR_CHILD_TEST").as_deref() {
            Ok("wait") => loop {
                thread::sleep(Duration::from_secs(1));
            },
            Ok("fail") => std::process::exit(7),
            _ => {}
        }
    }

    #[test]
    fn cancellation_and_deadline_checks_return_errors() {
        let cancellation = Cancellation(AtomicBool::new(false));
        let now = Instant::now();
        cancellation
            .check_before(now + Duration::from_secs(5), "deadline expired")
            .unwrap();
        assert_eq!(
            cancellation
                .check_before(now, "deadline expired")
                .unwrap_err()
                .to_string(),
            "deadline expired",
        );
        cancellation.0.store(true, Ordering::Relaxed);
        for deadline in [now, now + Duration::from_secs(5)] {
            assert!(cancellation
                .check_before(deadline, "deadline expired")
                .unwrap_err()
                .to_string()
                .contains("cancelled"));
        }
    }

    #[test]
    fn owned_dump_wait_propagates_success_and_nonzero_exit() {
        let cancellation = Cancellation(AtomicBool::new(false));
        test_child("success")
            .wait_until(Instant::now() + Duration::from_secs(10), &cancellation)
            .unwrap();
        let error = test_child("fail")
            .wait_until(Instant::now() + Duration::from_secs(10), &cancellation)
            .unwrap_err();
        assert!(error.to_string().contains("-FullAPI failed"));
        assert!(error.to_string().contains('7'));
    }

    #[test]
    fn cancellation_and_timeout_unwind_and_close_owned_child() {
        for cancelled in [false, true] {
            let cancellation = Cancellation(AtomicBool::new(false));
            let mut child = test_child("wait");
            let mut stdout = child.0.stdout.take().unwrap();
            let (sender, receiver) = mpsc::channel();
            let reader = thread::spawn(move || {
                let result = stdout.read_to_end(&mut Vec::new());
                let _ = sender.send(result);
            });
            let result = thread::scope(|scope| {
                if cancelled {
                    scope.spawn(|| {
                        thread::sleep(Duration::from_millis(20));
                        cancellation.0.store(true, Ordering::Relaxed);
                    });
                }
                (|| -> anyhow::Result<()> {
                    // Move the guard into the error-returning scope so cleanup is exercised
                    // by normal returns, exactly as in the CLI, without real signals.
                    let mut child = child;
                    let timeout = if cancelled {
                        Duration::from_secs(10)
                    } else {
                        Duration::from_millis(100)
                    };
                    child.wait_until(Instant::now() + timeout, &cancellation)?;
                    Ok(())
                })()
            });
            let error = result.unwrap_err().to_string();
            assert!(error.contains(if cancelled { "cancelled" } else { "Timed out" }));
            // EOF requires the owned child to close its stdout. Drop also waits to reap it.
            receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            reader.join().unwrap();
        }
    }
}
