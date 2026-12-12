//! `sigit --help` prints usage and exits without starting a session (#299).

use std::process::{Command, Stdio};

#[test]
fn help_flag_prints_usage_and_exits() {
    for flag in ["--help", "-h"] {
        let output = Command::new(env!("CARGO_BIN_EXE_sigit"))
            .arg(flag)
            // A build that mistook the flag for a session would sit in ACP
            // mode reading this.
            .stdin(Stdio::null())
            .output()
            .expect("sigit runs");

        assert!(output.status.success(), "{flag} exits 0");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("Usage:"), "{flag} prints usage: {stdout}");
        assert!(stdout.contains("sigit run"), "{flag} lists run: {stdout}");
        assert!(
            output.stderr.is_empty(),
            "{flag} logs nothing: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
