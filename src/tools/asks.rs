//! What a tool would ask for, from a permission and a target alone.

use crate::config::paths::Paths;
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::tools::{bash, target};

/// The asks of a call that needs `permission` for `on`: a shell line's are read off its commands
/// and a path's tell whether it leaves the project, as in the tools themselves.
pub fn of(paths: &Paths, permission: &str, on: &str) -> Result<Vec<Ask>, String> {
    const PATHS: [&str; 3] = [catalog::READ.name, catalog::SEARCH.name, catalog::EDIT.name];
    if permission == catalog::BASH.name {
        return Ok(bash::asks(paths, &paths.project, on));
    }
    if PATHS.contains(&permission) {
        return Ok(target::asks(permission, &target::resolve(paths, on)?));
    }
    Ok(vec![Ask::new(permission, on)])
}
