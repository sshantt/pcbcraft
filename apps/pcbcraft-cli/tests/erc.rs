//! Exercise `pcbcraft-cli erc` against native projects built with shared editing commands.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use pcbcraft_engine::{CONNECT_PINS, DELETE_WIRE, DRAW_WIRE, PLACE_SYMBOL, Session, no_connect, persistence};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Invoke the same binary a user runs, with a saved project and optional output flags.
fn run(project: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pcbcraft-cli"));
    command.args(["erc", "--project"]).arg(project);
    command
}

/// Seed one `no_connect_connected` error through shared editing commands while leaving other
/// pins unconnected as warnings. Each preceding resistor contributes two earlier warnings.
fn seeded_connected_no_connect_error(preceding_resistors: i64) -> Result<(Session, no_connect::Target), Box<dyn std::error::Error>> {
    let mut session = Session::default();
    session.apply("project.new", &json!({"name": "CLI ERC fixture"}))?;
    for i in 0..preceding_resistors {
        let x = (i % 16) * 25_400_000;
        let y = (1 + i / 16) * 25_400_000;
        session.apply(PLACE_SYMBOL, &json!({"definition": "resistor", "x_nm": x, "y_nm": y, "expected_revision": session.revision()}))?;
    }
    session.apply(PLACE_SYMBOL, &json!({"definition": "op-amp", "x_nm": 0, "y_nm": 0, "expected_revision": session.revision()}))?;
    let snapshot = session.snapshot().ok_or("missing synthetic project")?;
    let symbol = snapshot.symbols().last().ok_or("missing op-amp symbol")?;
    let terminals = symbol.terminals();
    let first = *terminals.first().ok_or("missing first op-amp terminal")?;
    let second = *terminals.get(1).ok_or("missing second op-amp terminal")?;
    let target = snapshot.no_connect_target(first).ok_or("missing no-connect target")?;
    session.apply(CONNECT_PINS, &json!({"from": first.inspect(), "to": second.inspect(), "expected_revision": session.revision()}))?;
    session.apply(no_connect::SET, &json!({"target": target, "marked": true, "expected_revision": session.revision()}))?;
    Ok((session, target))
}

/// Compare CLI and MCP reports against the same snapshot at their respective revisions,
/// and confirm exit status 1 with errors and 0 once cleared.
#[test]
fn cli_erc_exports_json_and_text_and_sets_exit_status_from_errors() -> TestResult {
    let temp = tempfile::tempdir()?;
    let (mut session, target) = seeded_connected_no_connect_error(0)?;
    let project = temp.path().join("fixture.pc");
    let snapshot = session.snapshot().ok_or("missing error snapshot")?;
    let expected = serde_json::to_value(pcbcraft_engine::erc::run(&snapshot, 0))?;
    let bytes = persistence::encode_packed(Arc::clone(&snapshot))?;
    fs::write(&project, &bytes)?;

    let first = run(&project).output()?;
    assert_eq!(first.status.code(), Some(1), "{}", String::from_utf8_lossy(&first.stderr));
    assert!(first.stderr.is_empty(), "{}", String::from_utf8_lossy(&first.stderr));
    let second = run(&project).output()?;
    assert_eq!(first.stdout, second.stdout);
    assert_eq!(fs::read(&project)?, bytes);
    let exported: Value = serde_json::from_slice(&first.stdout)?;
    assert_eq!(exported["error_count"], 1);
    assert_eq!(exported["report"], expected);
    let rules = exported["report"]["rules"].as_array().ok_or("missing registry rules")?;
    let nc_rule = rules.iter().find(|rule| rule["rule"] == "no_connect").ok_or("missing no_connect rule")?;
    let findings = nc_rule["result"]["no_connect_check"]["findings"].as_array().ok_or("missing no_connect findings")?;
    assert!(findings.iter().any(|item| item["rule"] == "no_connect_connected" && item["severity"] == "error"));

    // The MCP command stamps the open session's revision, not the saved snapshot's zero.
    let requests = temp.path().join("mcp-erc.jsonl");
    fs::write(
        &requests,
        concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"execute","arguments":{"command":"schematic.run_erc","params":{}}}}"#,
            "\n",
        ),
    )?;
    let mcp = Command::new(env!("CARGO_BIN_EXE_pcbcraft-cli"))
        .args(["mcp", "--read-only", "--project"])
        .arg(&project)
        .stdin(File::open(requests)?)
        .output()?;
    assert!(mcp.status.success(), "{}", String::from_utf8_lossy(&mcp.stderr));
    let mcp_stdout = String::from_utf8(mcp.stdout)?;
    let mcp_reply: Value = serde_json::from_str(mcp_stdout.lines().nth(1).ok_or("missing MCP reply")?)?;
    let mcp_text = mcp_reply["result"]["content"][0]["text"].as_str().ok_or("missing MCP tool text")?;
    let mcp_payload: Value = serde_json::from_str(mcp_text)?;
    let revision = mcp_payload["revision"].as_u64().ok_or("missing MCP revision")?;
    assert!(revision > 0);
    assert_eq!(exported["report"]["revision"], 0);
    assert_eq!(mcp_payload["erc_report"], serde_json::to_value(pcbcraft_engine::erc::run(&snapshot, revision))?);

    let text_path = temp.path().join("report.txt");
    let output = run(&project).args(["--format", "text", "--output"]).arg(&text_path).output()?;
    assert_eq!(output.status.code(), Some(1), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.stderr.is_empty() && output.stdout.is_empty());
    let text = fs::read_to_string(&text_path)?;
    assert!(text.contains("1 error(s)") && text.contains("no_connect_connected"), "{text}");
    let text_stdout = run(&project).args(["--format", "text"]).output()?;
    assert_eq!(text_stdout.status.code(), Some(1));
    assert_eq!(String::from_utf8(text_stdout.stdout)?, text);

    // Removing the error leaves unconnected-pin warnings only and exits 0.
    let snapshot = session.snapshot().ok_or("missing error snapshot")?;
    let wire = snapshot.wires().first().ok_or("missing conflicting wire")?.id();
    session.apply(DELETE_WIRE, &json!({"wire": wire, "expected_revision": session.revision()}))?;
    let clean = temp.path().join("clean.pc");
    fs::write(&clean, persistence::encode_packed(session.snapshot().ok_or("missing clean snapshot")?)?)?;
    let output = run(&clean).output()?;
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    let exported: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(exported["error_count"], 0);
    assert!(exported["report"]["total_findings"].as_u64().is_some_and(|count| count > 0), "{exported}");

    // Clearing the marker leaves zero errors; an empty project exports 0 errors and 0 findings.
    session.apply(no_connect::SET, &json!({"target": target, "marked": false, "expected_revision": session.revision()}))?;
    assert_eq!(pcbcraft_engine::erc::run(session.project().ok_or("missing unmarked snapshot")?, 0).error_count(), 0);
    let mut empty_session = Session::default();
    empty_session.apply("project.new", &json!({"name": "Empty CLI ERC"}))?;
    let empty_project = temp.path().join("empty.pc");
    fs::write(&empty_project, persistence::encode_packed(empty_session.snapshot().ok_or("missing empty snapshot")?)?)?;
    let empty_out = run(&empty_project).output()?;
    assert_eq!(empty_out.status.code(), Some(0), "{}", String::from_utf8_lossy(&empty_out.stderr));
    let empty_json: Value = serde_json::from_slice(&empty_out.stdout)?;
    assert_eq!(empty_json["error_count"], 0);
    assert_eq!(empty_json["report"]["total_findings"], 0);
    Ok(())
}

/// Earlier unconnected pins fill the detail list before the one connected-marker error.
/// Both exporters must still signal that error even though neither prints its finding.
#[test]
fn cli_erc_counts_an_error_beyond_the_detail_cap() -> TestResult {
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("truncated.pc");
    let (session, _) = seeded_connected_no_connect_error(129)?;
    fs::write(&project, persistence::encode_packed(session.snapshot().ok_or("missing truncated snapshot")?)?)?;
    let output = run(&project).output()?;
    assert_eq!(output.status.code(), Some(1), "{}", String::from_utf8_lossy(&output.stderr));
    let exported: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(exported["error_count"], 1);
    let rules = exported["report"]["rules"].as_array().ok_or("missing rules")?;
    let rule = rules.iter().find(|rule| rule["rule"] == "no_connect").ok_or("missing no_connect rule")?;
    assert_eq!(rule["truncated"], true);
    assert!(rule["total_findings"].as_u64().is_some_and(|count| count >= 259));
    let findings = rule["result"]["no_connect_check"]["findings"].as_array().ok_or("missing pin findings")?;
    assert_eq!(findings.len(), 256);
    assert!(findings.iter().all(|item| item["severity"] == "warning" && item["rule"] == "unconnected_pin"));

    let output = run(&project).args(["--format", "text"]).output()?;
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout)?;
    assert!(text.starts_with("1 error(s),") && text.contains(" (details truncated)") && !text.contains("no_connect_connected"));
    Ok(())
}

/// Text identifies each retained dangling wire end by the junction that the designer can inspect.
#[test]
fn cli_erc_text_identifies_both_dangling_wire_ends() -> TestResult {
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("wire.pc");
    let mut session = Session::default();
    session.apply("project.new", &json!({}))?;
    session
        .apply(DRAW_WIRE, &json!({"from":{"x_nm":0,"y_nm":0},"to":{"x_nm":25_400_000,"y_nm":0},"bends":[],"expected_revision":session.revision()}))?;
    let snapshot = session.snapshot().ok_or("missing wire snapshot")?;
    let ends: Vec<_> = snapshot.wire_end_targets().map(|(target, _)| target.junction).collect();
    assert_eq!(ends.len(), 2);
    fs::write(&project, persistence::encode_packed(snapshot)?)?;
    let output = run(&project).args(["--format", "text"]).output()?;
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout)?;
    for end in ends {
        let expected = format!("  warning: dangling_wire — {end}");
        assert!(text.lines().any(|line| line == expected), "missing {expected} in {text}");
    }
    Ok(())
}

/// Invalid, empty or repeated flags produce usage on stderr with status 2 and write nothing.
#[test]
fn cli_erc_rejects_invalid_arguments_with_status_two() -> TestResult {
    for args in [
        &["erc"][..],
        &["erc", "--project", ""],
        &["erc", "--project", "test.pc", "--output", ""],
        &["erc", "--project", "test.pc", "--format", "yaml"],
        &["erc", "--project", "test.pc", "--format", "JSON"],
        &["erc", "--project", "test.pc", "--project", "other.pc"],
        &["erc", "--project", "test.pc", "--format", "json", "--format", "text"],
        &["erc", "--project", "test.pc", "--output", "a.json", "--output", "b.json"],
        &["erc", "--project", "test.pc", "--output"],
        &["erc", "--project", "test.pc", "--bogus", "value"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_pcbcraft-cli")).args(args).output()?;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).starts_with("Usage: pcbcraft-cli"));
    }
    Ok(())
}

/// An output path equal to the input or an existing file must not clobber it; load failure must
/// not create output.
#[test]
fn cli_erc_open_and_output_failures_preserve_existing_files() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut session = Session::default();
    session.apply("project.new", &json!({}))?;
    let project = temp.path().join("fixture.pc");
    let bytes = persistence::encode_packed(session.snapshot().ok_or("missing empty snapshot")?)?;
    fs::write(&project, &bytes)?;

    let refusal = run(&project).arg("--output").arg(&project).output()?;
    assert_eq!(refusal.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("could not write ERC report"));
    assert!(refusal.stdout.is_empty());
    assert_eq!(fs::read(&project)?, bytes);

    let existing = temp.path().join("existing.json");
    fs::write(&existing, b"keep-me")?;
    let refusal = run(&project).arg("--output").arg(&existing).output()?;
    assert_eq!(refusal.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("could not write ERC report"));
    assert_eq!(fs::read(&existing)?, b"keep-me");

    let destination = temp.path().join("unwritten.json");
    let refusal = run(&temp.path().join("missing.pc")).arg("--output").arg(&destination).output()?;
    assert_eq!(refusal.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("could not open"));
    assert!(!destination.exists());
    Ok(())
}

/// Every directory, file name and file's bytes (including locks and journals) below `root`.
fn inventory(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Option<Vec<u8>>>> {
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            entries.insert(path.clone(), None);
            entries.extend(inventory(&path)?);
        } else {
            entries.insert(path.clone(), Some(fs::read(path)?));
        }
    }
    Ok(entries)
}

/// A report is never a new document inside its split input, even via the alternate entry
/// name or a managed subdirectory. The packed form can still export beside `project.pc`.
#[test]
fn cli_erc_keeps_report_destinations_outside_split_input() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("split");
    let (session, _) = seeded_connected_no_connect_error(0)?;
    let snapshot = session.snapshot().ok_or("missing error snapshot")?;
    for (name, bytes) in persistence::encode_documents(snapshot.clone())? {
        let file = root.join(name);
        fs::create_dir_all(file.parent().ok_or("missing document directory")?)?;
        fs::write(file, bytes)?;
    }
    assert!(root.join("sheets").is_dir());
    #[cfg(unix)]
    let alias = {
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(root.join("sheets"), &alias)?;
        alias
    };
    for (entry, alternate) in [("project.json", "project.pc"), ("project.pc", "project.json")] {
        if entry == "project.pc" {
            fs::rename(root.join(alternate), root.join(entry))?;
        }
        let before = inventory(&root)?;
        for input in [&root, &root.join(entry)] {
            for output in [
                root.join(alternate),
                root.join("sheets").join("report.txt"),
                root.join("sheets").join("..").join("report.txt"),
                #[cfg(unix)]
                alias.join("report.txt"),
            ] {
                let refusal = run(input).arg("--output").arg(output).output()?;
                assert_eq!(refusal.status.code(), Some(1));
                assert!(refusal.stdout.is_empty());
                assert!(String::from_utf8_lossy(&refusal.stderr).contains("outside the input project folder"));
                assert_eq!(inventory(&root)?, before);
            }
            let reopen = run(input).output()?;
            assert_eq!(reopen.status.code(), Some(1));
            assert!(reopen.stderr.is_empty());
            assert_eq!(serde_json::from_slice::<Value>(&reopen.stdout)?["error_count"], 1);
            assert_eq!(inventory(&root)?, before);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // The report's parent is writable; a directory above it can be traversed but not listed.
        let ancestor = temp.path().join("search-only");
        let parent = ancestor.join("reports");
        fs::create_dir_all(&parent)?;
        let before = inventory(&root)?;
        let expected = run(&root).output()?;
        assert_eq!(expected.status.code(), Some(1));
        assert!(expected.stderr.is_empty());
        assert_eq!(serde_json::from_slice::<Value>(&expected.stdout)?["error_count"], 1);

        let report = parent.join("report.json");
        let permissions = fs::metadata(&ancestor)?.permissions();
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o111))?;
        let export = run(&root).arg("--output").arg(&report).output();
        fs::set_permissions(&ancestor, permissions)?;
        let export = export?;
        assert_eq!(export.status, expected.status);
        assert!(export.stderr.is_empty(), "{}", String::from_utf8_lossy(&export.stderr));
        assert!(export.stdout.is_empty());
        assert_eq!(fs::read(report)?, expected.stdout);
        assert_eq!(inventory(&root)?, before);
    }
    let packed = temp.path().join("project.pc");
    fs::write(&packed, persistence::encode_packed(snapshot)?)?;
    let report = temp.path().join("report.json");
    let export = run(&packed).arg("--output").arg(&report).output()?;
    assert_eq!(export.status.code(), Some(1));
    assert!(export.stderr.is_empty() && export.stdout.is_empty());
    assert_eq!(serde_json::from_slice::<Value>(&fs::read(report)?)?["error_count"], 1);
    Ok(())
}

/// Exporting from a split project folder takes no writer lock and changes no file; after an
/// interrupted save the export refuses with no output and leaves the journal for the editor.
#[test]
fn cli_erc_does_not_lock_or_recover_a_split_project() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("split");
    let (session, _) = seeded_connected_no_connect_error(0)?;
    let original = persistence::encode_documents(session.snapshot().ok_or("missing error snapshot")?)?;
    for (name, bytes) in &original {
        let file = root.join(name);
        fs::create_dir_all(file.parent().ok_or("missing document directory")?)?;
        fs::write(file, bytes)?;
    }
    let before = inventory(temp.path())?;
    let named = run(&root).output()?;
    assert_eq!(named.status.code(), Some(1));
    assert!(named.stderr.is_empty());
    assert_eq!(serde_json::from_slice::<Value>(&named.stdout)?["error_count"], 1);
    for (cwd, operand) in [(&root, "."), (&root.join("sheets"), "..")] {
        let report = run(Path::new(operand)).current_dir(cwd).output()?;
        assert_eq!(report.stderr, named.stderr);
        assert_eq!(report.status, named.status);
        assert_eq!(report.stdout, named.stdout);
        let refusal = run(Path::new(operand)).current_dir(cwd).args(["--output", "report.json"]).output()?;
        assert!(String::from_utf8_lossy(&refusal.stderr).contains("outside the input project folder"));
        assert_eq!(refusal.status.code(), Some(1));
        assert!(refusal.stdout.is_empty());
        assert_eq!(inventory(temp.path())?, before);
    }
    for path in [&root, &root.join("project.json")] {
        for reserved in [root.join(".").join(".pcbcraft-save"), temp.path().join(".split.pcbcraft-lock")] {
            let refusal = run(path).arg("--output").arg(reserved).output()?;
            assert_eq!(refusal.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&refusal.stderr).contains("reserved project storage name"));
            assert!(refusal.stdout.is_empty());
            assert_eq!(inventory(temp.path())?, before);
        }
        let exported = run(path).output()?;
        assert_eq!(exported.status.code(), Some(1), "{}", String::from_utf8_lossy(&exported.stderr));
        let report: Value = serde_json::from_slice(&exported.stdout)?;
        assert_eq!(report["error_count"], 1);
        assert_eq!(inventory(temp.path())?, before);
    }

    let external = temp.path().join("report.json");
    let exported = run(&root).arg("--output").arg(&external).output()?;
    assert_eq!(exported.status.code(), Some(1));
    assert!(exported.stderr.is_empty());
    assert_eq!(serde_json::from_slice::<Value>(&fs::read(external)?)?["error_count"], 1);

    let changed = Arc::new(session.project().ok_or("missing error project")?.renamed("After recovery")?);
    let changed = persistence::encode_documents(changed)?;
    let interrupted = pcbcraft_storage::save(&root, Some(&original), &changed, &mut |phase| {
        if phase == "journal" { Err("simulated interruption".to_owned()) } else { Ok(()) }
    });
    assert!(matches!(interrupted, Err(ref message) if message.contains("simulated interruption")), "{interrupted:?}");
    let pending = inventory(temp.path())?;
    let destination = temp.path().join("unwritten.json");
    let refusal = run(&root).arg("--output").arg(&destination).output()?;
    assert_eq!(refusal.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("needs recovery"), "{}", String::from_utf8_lossy(&refusal.stderr));
    assert!(refusal.stdout.is_empty());
    assert_eq!(inventory(temp.path())?, pending);
    Ok(())
}
