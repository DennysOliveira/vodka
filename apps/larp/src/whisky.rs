//! The tester's arm file: `whisky-arm.env`, beside `vodka.exe`, names the
//! session's arm (`WHISKY_ARM`) and sets the `LARP_*` switches it turns on.
//!
//! The fleet rotates arms between play sessions, and the tester only plays
//! through the launcher, so the file has to reach the process before anything
//! reads a setting: [`apply`] runs at the top of `main`, before
//! `larp_core::logging::init` (an arm may set `LARP_LOG`) and while the
//! process still has one thread. An arm overrides whatever the launcher set,
//! and the title and any program started later inherit the result the usual
//! way. No file, no change: the program behaves as it does without this
//! module.
//!
//! The file is ASCII, one `KEY=VALUE` per line; a line starting with `#` is a
//! comment, blank lines are ignored, keys and values are trimmed, and a later
//! duplicate of a key wins. Only keys starting with `LARP_` are applied;
//! `WHISKY_ARM` names the arm and is not itself a setting. Everything else in
//! the file is ignored, so a note cannot change the session by accident.
//!
//! One INFO line says what happened, after logging starts: `whisky: arm=A
//! applied 3 settings: LARP_X=1 LARP_Y=0 ...`, `whisky: no arm file`, or
//! `whisky: arm file unreadable: <error>`. A file without a `WHISKY_ARM`
//! (or with an empty one) logs `arm=-`. An arm that sets `LARP_LOG` above
//! `info` filters this line out like it filters every other info line.

/// The arm file's name, looked for beside the executable.
const FILE: &str = "whisky-arm.env";

/// What the arm file holds: the arm's label and the settings to apply, in
/// the file's order, a later duplicate of a key replacing the earlier value.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Arm {
    pub label: Option<String>,
    pub vars: Vec<(String, String)>,
}

/// What [`apply`] found and did.
#[derive(Debug)]
pub enum Outcome {
    /// No `whisky-arm.env` beside the executable.
    NoFile,
    /// The file could not be read; nothing was applied.
    Unreadable(String),
    /// The file's settings were applied.
    Applied(Arm),
}

/// Reads `whisky-arm.env` beside this program's executable and applies its
/// settings to the process's environment.
pub fn apply() -> Outcome {
    let path = match std::env::current_exe() {
        Ok(exe) => exe.with_file_name(FILE),
        // Without the program's own path the file cannot be found, and
        // calling it absent would hide the reason.
        Err(e) => return Outcome::Unreadable(format!("this program's path: {e}")),
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Outcome::NoFile,
        Err(e) => return Outcome::Unreadable(format!("{}: {e}", path.display())),
    };
    let arm = parse(&text);
    // SAFETY: `main` calls this before it starts any thread (`logging::init`
    // and every worker come later), so no other thread reads or writes the
    // environment while it changes.
    unsafe {
        for (key, value) in &arm.vars {
            std::env::set_var(key, value);
        }
    }
    Outcome::Applied(arm)
}

/// Logs the one line that says what [`apply`] did; call after logging starts.
pub fn report(outcome: &Outcome) {
    match outcome {
        Outcome::NoFile => tracing::info!(target: "larp::whisky", "whisky: no arm file"),
        Outcome::Unreadable(error) => {
            // The error carries the file's path, which on some file systems
            // may hold a line break; the contract is exactly one line.
            let error = error.replace(['\r', '\n'], " ");
            tracing::info!(target: "larp::whisky", "whisky: arm file unreadable: {error}")
        }
        Outcome::Applied(arm) => {
            let label = arm.label.as_deref().unwrap_or("-");
            let mut settings = String::new();
            for (key, value) in &arm.vars {
                settings.push(' ');
                settings.push_str(key);
                settings.push('=');
                settings.push_str(value);
            }
            tracing::info!(
                target: "larp::whisky",
                "whisky: arm={label} applied {} settings:{settings}",
                arm.vars.len()
            );
        }
    }
}

/// The fields of `text`, read as the arm file says.
pub fn parse(text: &str) -> Arm {
    let mut arm = Arm::default();
    // Notepad writes a UTF-8 BOM by default; without this the first key would
    // be dropped for a file that looks right in every editor.
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        // `std::env::set_var` panics on a NUL, which a binary file read as
        // UTF-8 can still hold; a game must not fail to start over that.
        if key.contains('\0') || value.contains('\0') {
            continue;
        }
        if key == "WHISKY_ARM" {
            arm.label = (!value.is_empty()).then(|| value.to_owned());
        } else if key.starts_with("LARP_") {
            match arm.vars.iter_mut().find(|(seen, _)| seen.as_str() == key) {
                Some((_, current)) => *current = value.to_owned(),
                None => arm.vars.push((key.to_owned(), value.to_owned())),
            }
        }
    }
    arm
}

#[cfg(test)]
mod tests {
    use super::{Arm, parse};

    fn pairs(arm: &Arm) -> Vec<(&str, &str)> {
        arm.vars
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect()
    }

    #[test]
    fn ignores_comments_blank_lines_and_lines_without_equals() {
        let text = "\n# LARP_A=1\n   # LARP_B=2  \nLARP_C=3\nLARP_D\n  \n";
        assert_eq!(
            parse(text),
            Arm {
                label: None,
                vars: vec![("LARP_C".into(), "3".into())]
            }
        );
    }

    #[test]
    fn reads_the_arm_label() {
        let arm = parse("WHISKY_ARM=B\nLARP_A=1\n");
        assert_eq!(arm.label.as_deref(), Some("B"));
        assert_eq!(pairs(&arm), vec![("LARP_A", "1")]);
        // A label is not a setting, and an empty one is no label.
        assert_eq!(parse("WHISKY_ARM=\n").label, None);
    }

    #[test]
    fn ignores_keys_that_are_not_larp_settings() {
        let arm = parse("PATH=x\nwhisky_arm=lower\nWHISKY_ARM_MINOR=y\nLARP_Z=1\n");
        assert_eq!(arm.label, None);
        assert_eq!(pairs(&arm), vec![("LARP_Z", "1")]);
    }

    #[test]
    fn trims_keys_and_values() {
        let arm = parse("  LARP_A =  1  \nWHISKY_ARM =  B \n");
        assert_eq!(arm.label.as_deref(), Some("B"));
        assert_eq!(pairs(&arm), vec![("LARP_A", "1")]);
    }

    #[test]
    fn a_later_duplicate_wins() {
        let arm = parse("LARP_A=1\nLARP_B=2\nLARP_A=3\n");
        assert_eq!(pairs(&arm), vec![("LARP_A", "3"), ("LARP_B", "2")]);
        assert_eq!(
            parse("WHISKY_ARM=A\nWHISKY_ARM=C\n").label.as_deref(),
            Some("C")
        );
    }

    #[test]
    fn keeps_equals_signs_inside_values() {
        let arm = parse("LARP_X=a=b\n");
        assert_eq!(pairs(&arm), vec![("LARP_X", "a=b")]);
        let empty = parse("LARP_X=\n");
        assert_eq!(pairs(&empty), vec![("LARP_X", "")]);
    }

    #[test]
    fn accepts_crlf_line_endings() {
        let arm = parse("# comment\r\nWHISKY_ARM=C\r\nLARP_A=1\r\nLARP_B=two\r\n");
        assert_eq!(arm.label.as_deref(), Some("C"));
        assert_eq!(
            arm.vars,
            vec![
                ("LARP_A".into(), "1".into()),
                ("LARP_B".into(), "two".into())
            ]
        );
    }

    #[test]
    fn skips_a_utf8_bom() {
        let arm = parse("\u{feff}WHISKY_ARM=D\r\nLARP_A=1\r\n");
        assert_eq!(arm.label.as_deref(), Some("D"));
        assert_eq!(pairs(&arm), vec![("LARP_A", "1")]);
    }

    #[test]
    fn drops_a_setting_std_env_cannot_take() {
        // A binary file still reads as UTF-8 when its bytes are NULs;
        // `std::env::set_var` panics on that, so such a line is ignored.
        let arm = parse("LARP_A=1\0\nLARP_B=x\n");
        assert_eq!(pairs(&arm), vec![("LARP_B", "x")]);
    }
}
