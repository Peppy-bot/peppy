mod camera;
mod inventory;

use crate::host::{Host, HostError};
use crate::install::Installation;
use crate::inventory::{Endpoint, Inventory, Kind};
use crate::rules::NamingRules;
use daemon_config::hardware::VideoMode;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

/// The directories udev reads rules from. A file in an earlier directory
/// replaces the file with its name in a later one.
const RULES_DIRECTORIES: [&str; 5] = [
    "/etc/udev/rules.d",
    "/run/udev/rules.d",
    "/usr/local/lib/udev/rules.d",
    "/usr/lib/udev/rules.d",
    "/lib/udev/rules.d",
];

/// Debian keeps `/usr/sbin` off the `PATH` of a user.
const IP_PROGRAMS: [&str; 4] = ["/usr/sbin/ip", "/sbin/ip", "/usr/bin/ip", "/bin/ip"];

/// This computer.
#[derive(Debug)]
pub struct LinuxHost {
    /// Holds the pictures, and goes with them when the setup ends.
    pictures: TempDir,
}

impl LinuxHost {
    pub fn new() -> Result<Self, HostError> {
        TempDir::with_prefix("peppy-hardware-")
            .map(|pictures| Self { pictures })
            .map_err(|error| HostError::new("make a directory for camera pictures", error))
    }
}

impl Host for LinuxHost {
    fn inventory(&self) -> Result<Inventory, HostError> {
        // udev names a device after the kernel shows it. The wait fails when
        // the user has no inotify watch left, and the reading is still good:
        // a setup asks again for a device that it does not show yet.
        let _ = output("udevadm", &["settle", "--timeout=10"]);
        let database = output("udevadm", &["info", "--export-db"])?;
        let links = output(
            &self.ip_program()?,
            &["-details", "-json", "link", "show", "type", "can"],
        )?;
        inventory::read(&database, &links, Path::new("/sys"))
    }

    fn naming_rules(&self) -> Result<Vec<NamingRules>, HostError> {
        read_rules(&RULES_DIRECTORIES.map(Path::new))
    }

    fn ip_program(&self) -> Result<String, HostError> {
        IP_PROGRAMS
            .into_iter()
            .find(|path| Path::new(path).exists())
            .map(str::to_owned)
            .ok_or_else(|| {
                HostError::new(
                    "find the `ip` program",
                    "install the iproute2 package, and run this again",
                )
            })
    }

    fn offers(&self, capture_node: &Endpoint, mode: &VideoMode) -> Result<bool, HostError> {
        camera::offers(&capture_node.name, mode).map_err(|error| {
            HostError::new(
                format!("read what {} offers", capture_node.name),
                explain_refusal(&error),
            )
        })
    }

    fn take_picture(&self, capture_node: &Endpoint) -> Result<PathBuf, HostError> {
        let name = capture_node.name.trim_start_matches("/dev/");
        camera::take_picture(&capture_node.name, &self.pictures.path().join(name)).map_err(
            |error| {
                HostError::new(
                    format!("take a picture from {}", capture_node.name),
                    explain_refusal(&error),
                )
            },
        )
    }

    fn user_of(&self, endpoint: &Endpoint) -> Result<Option<String>, HostError> {
        if endpoint.kind() == Kind::CanInterface {
            return Ok(has_can_reader(Path::new("/proc/net/can"), &endpoint.name)
                .then(|| "a program that reads its CAN frames".to_owned()));
        }
        Ok(process_with_open_file(Path::new("/proc"), &endpoint.name))
    }

    fn can_open(&self, endpoint: &Endpoint) -> bool {
        use rustix::fs::{Access, access};
        access(&endpoint.name, Access::READ_OK | Access::WRITE_OK).is_ok()
    }

    fn install(&self, installation: &Installation) -> Result<(), HostError> {
        let failed = |cause: &dyn std::fmt::Display| HostError::new("install the rules", cause);
        let staged = self.pictures.path().join("staged.rules");
        fs::write(&staged, &installation.rules).map_err(|error| failed(&error))?;
        let (program, arguments): (_, &[_]) = if rustix::process::geteuid().is_root() {
            ("sh", &["-c"])
        } else {
            ("sudo", &["sh", "-c"])
        };
        let status = Command::new(program)
            .args(arguments)
            .arg(installation.script(&staged))
            .status()
            .map_err(|error| failed(&error))?;
        if status.success() {
            return Ok(());
        }
        Err(failed(&format!(
            "the commands above stopped with {status}. Read the message above, correct it, and \
             run this setup again"
        )))
    }
}

fn explain_refusal(error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return "your user is not allowed to. Run `sudo usermod -aG video $USER`, log out and \
                log in again"
            .to_owned();
    }
    error.to_string()
}

fn output(program: &str, arguments: &[&str]) -> Result<String, HostError> {
    let failed = |cause: &dyn std::fmt::Display| {
        HostError::new(format!("run `{program} {}`", arguments.join(" ")), cause)
    };
    let output = Command::new(program)
        .args(arguments)
        .output()
        .map_err(|error| failed(&error))?;
    if !output.status.success() {
        return Err(failed(&String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn read_rules(directories: &[&Path]) -> Result<Vec<NamingRules>, HostError> {
    let mut files: BTreeMap<OsString, PathBuf> = BTreeMap::new();
    for directory in directories {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(unreadable(directory, &error)),
        };
        for entry in entries {
            let entry = entry.map_err(|error| unreadable(directory, &error))?;
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "rules")
            {
                files.entry(entry.file_name()).or_insert(path);
            }
        }
    }
    files
        .into_values()
        .filter_map(|path| match fs::read(&path) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                Some(Ok(NamingRules { path, text }))
            }
            // netplan writes files that only root reads. The check after an
            // installation finds a name that one of them gives.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => None,
            Err(error) => Some(Err(unreadable(&path, &error))),
        })
        .collect()
}

fn unreadable(path: &Path, error: &io::Error) -> HostError {
    HostError::new(format!("read {}", path.display()), error)
}

/// Whether the receive lists of the kernel hold `interface`. Each list names
/// the interface at the start of a line for each reader.
fn has_can_reader(lists: &Path, interface: &str) -> bool {
    let Ok(entries) = fs::read_dir(lists) else {
        return false;
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("rcvlist_"))
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .any(|list| {
            list.lines()
                .any(|line| line.split_whitespace().next() == Some(interface))
        })
}

/// A process that has `path` open. The kernel shows a user the open files of
/// that user's processes.
fn process_with_open_file(processes: &Path, path: &str) -> Option<String> {
    let own = std::process::id().to_string();
    fs::read_dir(processes)
        .ok()?
        .flatten()
        .filter(|process| process.file_name().to_str() != Some(own.as_str()))
        .find(|process| {
            fs::read_dir(process.path().join("fd")).is_ok_and(|files| {
                files
                    .flatten()
                    .filter_map(|file| fs::read_link(file.path()).ok())
                    .any(|target| target == Path::new(path))
            })
        })
        .map(|process| {
            let id = process.file_name().to_string_lossy().into_owned();
            let program = fs::read_to_string(process.path().join("comm")).unwrap_or_default();
            format!("{} (process {id})", program.trim())
        })
}

#[cfg(test)]
mod tests {
    use super::{has_can_reader, process_with_open_file, read_rules};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use tempfile::TempDir;

    #[test]
    fn a_rules_file_replaces_the_one_with_its_name_in_a_later_directory() {
        let root = TempDir::new().unwrap();
        let [host, vendor] = ["etc", "lib"].map(|name| root.path().join(name));
        for (directory, file, text) in [
            (&host, "60-so101.rules", "host"),
            (&host, "99-openarm-cameras.rules.bak", "backup"),
            (&vendor, "60-so101.rules", "vendor"),
            (&vendor, "60-serial.rules", "serial"),
        ] {
            fs::create_dir_all(directory).unwrap();
            fs::write(directory.join(file), text).unwrap();
        }

        let rules = read_rules(&[&host, &root.path().join("absent"), &vendor]).unwrap();

        let found: Vec<(String, &str)> = rules
            .iter()
            .map(|rules| {
                let path = rules.path.strip_prefix(root.path()).unwrap();
                (path.display().to_string(), rules.text.as_str())
            })
            .collect();
        assert_eq!(
            found,
            [
                ("lib/60-serial.rules".to_owned(), "serial"),
                ("etc/60-so101.rules".to_owned(), "host"),
            ]
        );
    }

    #[test]
    fn a_rules_file_that_only_root_reads_is_left_out() {
        let directory = TempDir::new().unwrap();
        let [secret, open] =
            ["90-netplan.rules", "99-open.rules"].map(|name| directory.path().join(name));
        fs::write(&open, "open").unwrap();
        fs::write(&secret, "secret").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads a file whatever its mode.
        let hidden = fs::read(&secret).is_err();

        let rules = read_rules(&[directory.path()]).unwrap();

        assert_eq!(rules.len(), if hidden { 1 } else { 2 });
        assert_eq!(rules.last().unwrap().path, open);
    }

    #[test]
    fn a_can_reader_shows_in_a_receive_list() {
        let lists = TempDir::new().unwrap();
        fs::write(
            lists.path().join("rcvlist_all"),
            "\nreceive list 'rx_all':\n  (any: no entry)\n  device   can_id   can_mask  function  \
             userdata   matches  ident\n   left_arm     000    00000000  0  0  5  raw\n  (can1: \
             no entry)\n",
        )
        .unwrap();

        assert!(has_can_reader(lists.path(), "left_arm"));
        assert!(!has_can_reader(lists.path(), "can1"));
        assert!(!has_can_reader(&lists.path().join("absent"), "can1"));
    }

    #[test]
    fn a_process_with_the_device_open_is_named() {
        let processes = TempDir::new().unwrap();
        let files = processes.path().join("4242/fd");
        fs::create_dir_all(&files).unwrap();
        fs::write(processes.path().join("4242/comm"), "motor_driver\n").unwrap();
        symlink("/dev/ttyACM0", files.join("7")).unwrap();

        assert_eq!(
            process_with_open_file(processes.path(), "/dev/ttyACM0").as_deref(),
            Some("motor_driver (process 4242)")
        );
        assert_eq!(
            process_with_open_file(processes.path(), "/dev/ttyACM1"),
            None
        );
    }
}
