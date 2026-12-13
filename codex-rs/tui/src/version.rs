/// The current Codex CLI version as embedded at compile time.
#[cfg(not(test))]
pub const CODEX_CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

// Render and compare against the same fixture version in TUI unit tests on every release.
#[cfg(test)]
pub const CODEX_CLI_VERSION: &str = "0.0.0";
