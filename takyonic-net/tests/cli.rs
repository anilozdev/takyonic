//! CLI subprocess tests for version, help, and unknown-flag handling.

use std::error::Error;
use std::process::Command;

#[test]
fn version_flags_print_version_and_exit_zero() -> Result<(), Box<dyn Error>> {
    for flag in ["--version", "-V"] {
        let output = Command::new(env!("CARGO_BIN_EXE_takyonic"))
            .arg(flag)
            .output()?;
        assert!(output.status.success(), "{flag} failed: {output:?}");
        let text = String::from_utf8(output.stdout)?;
        assert_eq!(
            text.trim(),
            format!("takyonic {}", env!("CARGO_PKG_VERSION"))
        );
    }
    Ok(())
}

#[test]
fn help_flags_document_every_supported_flag() -> Result<(), Box<dyn Error>> {
    for flag in ["--help", "-h"] {
        let output = Command::new(env!("CARGO_BIN_EXE_takyonic"))
            .arg(flag)
            .output()?;
        assert!(output.status.success(), "{flag} failed: {output:?}");
        let text = String::from_utf8(output.stdout)?;
        for expected in [
            "--data-dir",
            "--listen",
            "--pg-listen",
            "--exec",
            "--backup",
            "--restore",
            "--auth",
            "--password",
            "--password-env",
            "scram-sha-256",
            "--version",
            "--help",
            "127.0.0.1:7080",
        ] {
            assert!(text.contains(expected), "help missing {expected}: {text}");
        }
    }
    Ok(())
}

#[test]
fn unknown_flag_exits_nonzero_with_message() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_takyonic"))
        .arg("--definitely-not-a-flag")
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("unknown option"), "stderr: {stderr}");
    Ok(())
}
