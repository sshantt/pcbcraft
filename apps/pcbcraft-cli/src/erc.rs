//! Headless presentation of the shared electrical rules report.

use std::{
    ffi::OsString,
    fmt::Write as _,
    fs::OpenOptions,
    io::Write as _,
    path::{Path, PathBuf},
    process::ExitCode,
};

use pcbcraft_engine::erc::{self, Report, RuleResult};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Json,
    Text,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Options<'a> {
    project: &'a Path,
    format: Format,
    output: Option<&'a Path>,
}

/// Require one project and accept each optional flag once; paths need not be UTF-8.
pub(super) fn options(args: &[OsString]) -> Option<Options<'_>> {
    let (mut project, mut format, mut output) = (None, None, None);
    for pair in args.chunks(2) {
        match pair {
            [flag, path] if flag == "--project" && project.is_none() && !path.is_empty() => project = Some(Path::new(path)),
            [flag, value] if flag == "--format" && format.is_none() => {
                format = Some(match value.to_str()? {
                    "json" => Format::Json,
                    "text" => Format::Text,
                    _ => return None,
                });
            }
            [flag, path] if flag == "--output" && output.is_none() && !path.is_empty() => output = Some(Path::new(path)),
            _ => return None,
        }
    }
    Some(Options { project: project?, format: format.unwrap_or(Format::Json), output })
}

/// Reserve the storage layer's control filenames wherever the report is written. Looking at the
/// leaf rather than comparing parent paths also covers relative paths and aliased directories.
fn storage_control_name(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy();
        let leaf = name.split(':').next().unwrap_or_default().trim_end_matches([' ', '.']).to_ascii_lowercase();
        leaf == ".pcbcraft-save" || (leaf.starts_with('.') && leaf.ends_with(".pcbcraft-lock"))
    })
}

/// Looking up a known name on Unix requires search permission, not permission to list its directory.
#[cfg(unix)]
fn directory_id(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let metadata = path.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn directory_id(path: &Path) -> std::io::Result<same_file::Handle> {
    same_file::Handle::from_path(path)
}

/// Resolve the new report's existing parent and compare directory identities, so alternate
/// spellings of a split project (including directory links) cannot turn the report into input.
fn report_destination(path: &Path, root: Option<&Path>) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};

    if storage_control_name(path) {
        return Err(Error::new(ErrorKind::InvalidInput, "reserved project storage name"));
    }
    let Some(root) = root else { return Ok(path.to_owned()) };
    let name = path.file_name().filter(|name| path.as_os_str().as_encoded_bytes().ends_with(name.as_encoded_bytes()));
    let name = name.ok_or_else(|| Error::new(ErrorKind::InvalidInput, "expected a report filename"))?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).canonicalize()?;
    let source = directory_id(root)?;
    for ancestor in parent.ancestors() {
        if directory_id(ancestor)? == source {
            return Err(Error::new(ErrorKind::InvalidInput, "choose an output outside the input project folder"));
        }
    }
    Ok(parent.join(name))
}

/// Evaluate the same rules as the editor and MCP, on a saved snapshot (revision zero).
/// Return a finding status only after successful export. Never overwrite an existing path.
pub(super) fn run(options: Options<'_>) -> Result<ExitCode, String> {
    let (project, root) =
        pcbcraft_storage::preview_with_root(options.project).map_err(|error| format!("could not open {}: {error}", options.project.display()))?;
    let report = erc::run(&project, 0);
    let errors = report.error_count();
    let mut rendered = match options.format {
        Format::Json => {
            let report = serde_json::to_value(&report).map_err(|error| format!("could not encode ERC report: {error}"))?;
            serde_json::to_string_pretty(&serde_json::json!({"error_count": errors, "report": report}))
                .map_err(|error| format!("could not encode ERC report: {error}"))?
        }
        Format::Text => text(&report).map_err(|error| format!("could not format ERC report: {error}"))?,
    };
    rendered.push('\n');
    if let Some(path) = options.output {
        report_destination(path, root.as_deref())
            .and_then(|destination| OpenOptions::new().write(true).create_new(true).open(destination))
            .and_then(|mut output| output.write_all(rendered.as_bytes()))
            .map_err(|error| format!("could not write ERC report to {}: {error}", path.display()))?;
    } else {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(rendered.as_bytes())
            .and_then(|()| stdout.flush())
            .map_err(|error| format!("could not write ERC report to stdout: {error}"))?;
    }
    Ok(if errors == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// List retained details in registry order and print exact totals independently of that limit.
fn text(report: &Report) -> Result<String, std::fmt::Error> {
    let mut text = format!("{} error(s), {} finding(s)", report.error_count(), report.total_findings);
    for rule in &report.rules {
        write!(text, "\n\n{} ({}): {} finding(s)", rule.title, rule.rule, rule.total_findings)?;
        if rule.truncated {
            text.push_str(" (details truncated)");
        }
        match &rule.result {
            RuleResult::NoConnectCheck(result) => {
                for item in &result.findings {
                    write!(text, "\n  {}: {} — part {}, pin {}", item.severity, item.rule, item.target.part, item.target.terminal)?;
                }
                for item in &result.wire_findings {
                    write!(text, "\n  {}: {} — {}", item.severity, item.rule, item.target.junction)?;
                }
            }
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    /// Control names stay reserved across case, directory spellings and Windows filename aliases.
    #[test]
    fn report_names_keep_storage_controls_reserved() {
        for name in [".pcbcraft-save", "dir/.PCBCRAFT-SAVE. ", ".split.pcbcraft-lock", ".split.pcbcraft-lock:stream"] {
            assert!(storage_control_name(Path::new(name)), "{name}");
        }
        for name in [".pcbcraft-save.json", "report.json", "report.pcbcraft-lock"] {
            assert!(!storage_control_name(Path::new(name)), "{name}");
        }
    }

    /// Require `--project` once, default to JSON on stdout, accept optional flags in any order,
    /// and refuse empty paths, duplicates, unknown flags and invalid formats.
    #[test]
    fn options_validate_required_project_and_optional_flags() {
        assert_eq!(
            options(&args(&["--project", "--review.pc"])),
            Some(Options { project: Path::new("--review.pc"), format: Format::Json, output: None })
        );
        assert_eq!(
            options(&args(&["--format", "text", "--output", "erc.txt", "--project", "board.pc"])),
            Some(Options { project: Path::new("board.pc"), format: Format::Text, output: Some(Path::new("erc.txt")) })
        );
        for bad in [
            &[][..],
            &["--project", ""],
            &["--project", "a.pc", "--output", ""],
            &["--project", "a.pc", "--project", "b.pc"],
            &["--project", "a.pc", "--format", "yaml"],
            &["--project", "a.pc", "--format", "JSON"],
            &["--project", "a.pc", "--format", "json", "--format", "text"],
            &["--project", "a.pc", "--output", "a.json", "--output", "b.json"],
            &["--project", "a.pc", "--output"],
            &["--project", "a.pc", "--bogus", "value"],
        ] {
            assert_eq!(options(&args(bad)), None, "{bad:?}");
        }
    }
}
