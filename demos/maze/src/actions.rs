//! The action references the junction arbiter may load, resolved in memory.

use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_runtime::{ActionError, ActionResolver};

/// The back-off and the maze image the arbiter replays with a bound turn.
pub struct ActionSet {
    maze: VerifiedImage,
    reverse: VerifiedImage,
}

impl ActionSet {
    pub fn new(maze: VerifiedImage, reverse: VerifiedImage) -> Self {
        Self { maze, reverse }
    }
}

impl ActionResolver for ActionSet {
    fn actions(&self) -> Vec<Box<str>> {
        vec!["maze.csa".into(), "reverse.csa".into()]
    }

    fn resolve(&self, action: &str) -> Result<VerifiedImage, ActionError> {
        match action {
            "maze.csa" => Ok(self.maze.clone()),
            "reverse.csa" => Ok(self.reverse.clone()),
            other => Err(ActionError::Unknown(other.to_owned())),
        }
    }
}
