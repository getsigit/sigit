//! Inference that runs inside this process.
//!
//! This is the only module that names the `onde` crate. The rest of siGit Code
//! deals in [`OnDeviceEngine`], [`LocalBackend`], `models::ModelConfig` and the
//! model catalogue functions exported here.
//!
//! The `on-device` cargo feature (on by default) picks the implementation:
//! `engine.rs` runs models, `unavailable.rs` is a stand-in with the same API
//! for a cloud-only build. Call sites compile against either, so they don't
//! need `cfg` attributes; what the user sees is decided by [`AVAILABLE`].

#[cfg(feature = "on-device")]
mod engine;
#[cfg(feature = "on-device")]
pub(crate) use engine::*;

#[cfg(not(feature = "on-device"))]
mod unavailable;
#[cfg(not(feature = "on-device"))]
pub(crate) use unavailable::*;

/// Whether this build can run models itself.
pub(crate) const AVAILABLE: bool = cfg!(feature = "on-device");

/// Shown where someone asks for on-device inference in a cloud-only build.
pub(crate) const NOT_BUILT: &str = "This build of siGit Code has no on-device inference. \
    Sign in with `/login` and pick a siGit Code Cloud tier with `/models`.";

/// Whether the built-in slash command `name` (without the `/`) has nothing to
/// act on in this build.
pub(crate) fn hides_command(name: &str) -> bool {
    !AVAILABLE && matches!(name, "local" | "load")
}

/// `help` without the lines for commands this build hides.
pub(crate) fn help_text(help: &str) -> String {
    help.lines()
        .filter(|line| {
            let command = line.strip_prefix('/').and_then(|l| l.split(' ').next());
            !command.is_some_and(hides_command)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Lifecycle state of the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "on-device"), allow(dead_code))]
pub(crate) enum EngineStatus {
    Unloaded,
    Loading,
    Ready,
    Generating,
    Error,
}

impl std::fmt::Display for EngineStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unloaded => "unloaded",
            Self::Loading => "loading",
            Self::Ready => "ready",
            Self::Generating => "generating",
            Self::Error => "error",
        })
    }
}

/// A point-in-time snapshot of the engine, for status output.
#[cfg_attr(not(feature = "on-device"), allow(dead_code))]
pub(crate) struct EngineInfo {
    pub(crate) status: EngineStatus,
    pub(crate) model_name: Option<String>,
    pub(crate) approx_memory: Option<String>,
    pub(crate) history_length: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_drops_only_the_commands_this_build_hides() {
        let help = help_text("/load          - load\n/local [on|off]- toggle\n/login - sign in");
        assert!(help.contains("/login"), "{help}");
        assert_eq!(help.contains("/load "), AVAILABLE, "{help}");
        assert_eq!(help.contains("/local "), AVAILABLE, "{help}");
    }
}
