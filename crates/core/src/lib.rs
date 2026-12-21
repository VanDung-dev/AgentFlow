pub mod config;
pub mod discovery;
pub mod git;
pub mod provider;
pub mod resources;
pub mod worktree;

mod foundation;
pub(crate) mod process;
pub(crate) mod project_fs;
pub use foundation::{error, observation};

mod runtime;
pub use runtime::{evidence, execution, orchestration, project, quality};

mod maintenance;
pub use maintenance::{migration, recovery};
