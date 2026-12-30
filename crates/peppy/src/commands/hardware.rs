use std::path::PathBuf;
use std::sync::Arc;

use clap::Subcommand;

use super::Command;
use crate::context::AppContext;
#[cfg(not(target_os = "linux"))]
use crate::error::Error;
use crate::error::Result;

#[derive(Debug, Subcommand)]
pub enum HardwareCommands {
    /// Give the arms and cameras of a robot the names that its launcher opens (asks you to connect them, and may prompt for sudo)
    Setup {
        /// The robot, such as `so101`, `openarm_v1` or `openarm_v2`, or the path of a hardware document
        robot: PathBuf,
    },
    /// Check that the names of a robot's devices lead to the hardware that was set up
    Status {
        /// The robot, such as `so101`, `openarm_v1` or `openarm_v2`, or the path of a hardware document
        robot: PathBuf,
    },
}

#[derive(Debug)]
pub struct HardwareCommand {
    pub command: HardwareCommands,
}

impl Command for HardwareCommand {
    #[cfg(target_os = "linux")]
    fn execute(self, _ctx: &Arc<AppContext>) -> Result<()> {
        match self.command {
            HardwareCommands::Setup { robot } => linux::setup(&robot),
            HardwareCommands::Status { robot } => linux::status(&robot),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn execute(self, _ctx: &Arc<AppContext>) -> Result<()> {
        Err(Error::ExecutionFailed(
            "`peppy hardware` works on Linux. Run it on the Linux computer that the robot is \
             wired to."
                .to_owned(),
        ))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io::{self, Write as _};
    use std::path::Path;

    use daemon_config::consts::PeppyDirs;
    use daemon_config::hardware::{RobotHardware, RobotHardwareParser, RobotName};
    use hardware::{
        DeviceStatus, Host, LinuxHost, NoAnswer, Operator, Outcome, RulesFile, launch_arguments,
        rules_path,
    };

    use crate::commands::confirm::confirm_prompt;
    use crate::commands::menu::{Menu, MenuAnswer, can_show_menu};
    use crate::commands::{looks_like_fs_path, report_as_info};
    use crate::error::{Error, Result};

    fn failed(error: impl std::fmt::Display) -> Error {
        Error::ExecutionFailed(error.to_string())
    }

    pub(super) fn setup(robot: &Path) -> Result<()> {
        if !can_show_menu() {
            return Err(failed(
                "`peppy hardware setup` asks you to connect devices. Run it in a terminal.",
            ));
        }
        let (name, hardware) = load(robot, &PeppyDirs::default())?;
        let host = LinuxHost::new().map_err(failed)?;
        let outcome = hardware::setup(&name, &hardware, &host, &mut Terminal).map_err(failed)?;
        println!(
            "{}",
            match outcome {
                Outcome::AlreadySetUp => "Each device is already set up. Nothing was changed.",
                Outcome::Installed => "Each device is set up.",
            }
        );
        println!(
            "To check the devices later, run `peppy hardware status {}`.",
            robot.display()
        );
        print_launch_arguments(&hardware);
        Ok(())
    }

    pub(super) fn status(robot: &Path) -> Result<()> {
        let (name, hardware) = load(robot, &PeppyDirs::default())?;
        let host = LinuxHost::new().map_err(failed)?;
        let path = rules_path(&name);
        let file = host
            .naming_rules()
            .map_err(failed)?
            .into_iter()
            .find(|rules| rules.path == path)
            .map_or_default(|rules| RulesFile::parse(&rules.text));
        let inventory = host.inventory().map_err(failed)?;
        let statuses = hardware::check(&hardware, &file, &inventory, |node| host.can_open(node));

        println!("Hardware of {name}");
        println!("{}", "-".repeat("Hardware of ".len() + name.as_str().len()));
        for status in &statuses {
            println!("  {:<23}: {}", status.label, state(status));
        }
        if statuses.iter().any(DeviceStatus::is_failure) {
            return Err(failed(format!(
                "Some devices are not ready. Run `peppy hardware setup {}` to set them up.",
                robot.display()
            )));
        }
        print_launch_arguments(&hardware);
        Ok(())
    }

    fn state(status: &DeviceStatus) -> String {
        let name = &status.name;
        match (&status.problem, &status.hardware) {
            (None, Some(hardware)) => format!("OK ({name} is {hardware})"),
            (None, None) => format!("OK ({name})"),
            (Some(problem), _) if status.is_failure() => format!("FAILED ({name}: {problem})"),
            (Some(problem), _) => format!("optional ({name}: {problem})"),
        }
    }

    fn print_launch_arguments(hardware: &RobotHardware) {
        let arguments = launch_arguments(hardware);
        if arguments.is_empty() {
            return;
        }
        println!();
        println!("The launcher of this robot opens other names unless you add these arguments to");
        println!("`peppy stack launch` or `peppy stack join`:");
        println!();
        println!("  {}", arguments.join(" \\\n  "));
    }

    /// Reads the hardware document that `robot` names: a file where it
    /// stands, or a document of a repository.
    fn load(robot: &Path, dirs: &PeppyDirs) -> Result<(RobotName, RobotHardware)> {
        let path = if looks_like_fs_path(robot) {
            robot.to_owned()
        } else {
            let name = robot.to_string_lossy();
            core_node::resolve_repo_hardware_path(&name, dirs, &report_as_info)
                .map_err(|error| unknown_robot(&name, &error, dirs))?
        };
        let in_file = |error: &dyn std::fmt::Display| {
            failed(format!("hardware document {}: {error}", path.display()))
        };
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let name = RobotName::try_from(stem.into_owned()).map_err(|error| in_file(&error))?;
        let hardware = RobotHardwareParser::from_path(&path).map_err(|error| in_file(&error))?;
        Ok((name, hardware))
    }

    fn unknown_robot(name: &str, error: &str, dirs: &PeppyDirs) -> Error {
        let known = core_node::repo_hardware_names(dirs).unwrap_or_default();
        if known.iter().any(|known| known == name) {
            return failed(error);
        }
        let known = if known.is_empty() {
            "The repositories on this computer have no hardware document.".to_owned()
        } else {
            format!("Write one of: {}.", known.join(", "))
        };
        failed(format!(
            "No robot is named `{name}`. {known} Run `peppy repo refresh` to read the latest \
             documents of the repositories."
        ))
    }

    struct Terminal;

    impl Operator for Terminal {
        fn tell(&mut self, text: &str) {
            println!("{text}\n");
        }

        fn wait_until_done(&mut self, instruction: &str) -> std::result::Result<(), NoAnswer> {
            print!("{instruction}\nPress Enter when it is done, or type q to cancel: ");
            io::stdout().flush().map_err(terminal_failed)?;
            let mut line = String::new();
            let read = io::stdin().read_line(&mut line).map_err(terminal_failed)?;
            println!();
            if read == 0 || line.trim().eq_ignore_ascii_case("q") {
                return Err(NoAnswer::Cancelled);
            }
            Ok(())
        }

        fn confirm(&mut self, question: &str) -> std::result::Result<bool, NoAnswer> {
            let answer = confirm_prompt(&format!("{question} [y/N] "), None);
            println!();
            answer.map_err(terminal_failed)
        }

        fn choose(
            &mut self,
            question: &str,
            options: &[String],
        ) -> std::result::Result<usize, NoAnswer> {
            let menu = Menu {
                title: question,
                options,
                start: 0,
            };
            match menu.show().map_err(terminal_failed)? {
                MenuAnswer::Selected(position) => Ok(position),
                MenuAnswer::Cancelled => Err(NoAnswer::Cancelled),
            }
        }
    }

    fn terminal_failed(error: impl std::fmt::Display) -> NoAnswer {
        NoAnswer::TerminalFailed(error.to_string())
    }

    #[cfg(test)]
    mod tests {
        use super::{load, state};
        use daemon_config::consts::PeppyDirs;
        use hardware::{DeviceStatus, Problem};
        use std::path::Path;

        const DOCUMENT: &str = r#"{
            peppy_schema: "hardware/v1",
            description: ["A test robot."],
            devices: [{ label: "arm", serial_port: { path: "/dev/arm" } }],
        }"#;

        #[test]
        fn a_path_loads_the_document_and_names_the_robot_after_the_file() {
            let directory = tempfile::tempdir().unwrap();
            let dirs = PeppyDirs::new(directory.path().to_path_buf());
            let path = directory.path().join("so101.json5");
            std::fs::write(&path, DOCUMENT).unwrap();

            let (name, hardware) = load(&path, &dirs).unwrap();
            assert_eq!(name.as_str(), "so101");
            assert_eq!(hardware.devices.len(), 1);

            let spaced = directory.path().join("so 101.json5");
            std::fs::write(&spaced, DOCUMENT).unwrap();
            let error = load(&spaced, &dirs).unwrap_err().to_string();
            assert!(error.contains("cannot name a robot"), "{error}");
        }

        #[test]
        fn an_unknown_robot_is_refused_with_what_to_run() {
            let directory = tempfile::tempdir().unwrap();
            let dirs = PeppyDirs::new(directory.path().to_path_buf());

            let error = load(Path::new("so102"), &dirs).unwrap_err().to_string();

            assert!(error.contains("No robot is named `so102`"), "{error}");
            assert!(error.contains("peppy repo refresh"), "{error}");
        }

        #[test]
        fn an_absent_optional_device_does_not_read_as_a_failure() {
            let status = |optional| DeviceStatus {
                label: "leader arm".to_owned(),
                name: "/dev/so101_leader".to_owned(),
                optional,
                hardware: None,
                problem: Some(Problem::NotSetUp),
            };

            assert_eq!(
                state(&status(true)),
                "optional (/dev/so101_leader: not set up)"
            );
            assert_eq!(
                state(&status(false)),
                "FAILED (/dev/so101_leader: not set up)"
            );
        }
    }
}
