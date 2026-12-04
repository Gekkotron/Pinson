//! MCP endpoint: lets an AI assistant read listening history and manage playlists.

pub mod songs;
pub mod tools;

/// What every tool needs: the shared services and the songs seen in earlier tool results.
#[derive(Clone)]
pub struct Ctx {
    pub services: crate::api::Services,
    pub seen: songs::SeenSongs,
}

impl Ctx {
    pub fn new(services: crate::api::Services) -> Ctx {
        Ctx {
            services,
            seen: songs::SeenSongs::default(),
        }
    }
}
